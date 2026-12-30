use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What the CALLER knows about the media type. `Auto` means nobody said, and only then
/// may the server guess.
///
/// This used to be a bare `movie: bool` derived from `params.movie.is_some()`, which
/// gave the server no way to tell "the user chose TV" from "the user said nothing" —
/// so the web remote's TV toggle was silently downgraded to a guess. Typing "furious"
/// with TV selected then resolved to a 2017 film of the same name, because auto-detect
/// scores on vote count and an established film outvotes a brand-new series. An
/// explicit choice is authoritative. 2026-08-27.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Auto,
    Movie,
    Tv,
}

/// Read the media kind off the query string. `movie=1` forces movie; `movie=0` means
/// explicitly NOT a movie rather than "movie mode with a falsy value", which is what a
/// presence check made it mean; `tv=1` forces TV; neither present is Auto.
pub fn parse_media_kind(movie: Option<&str>, tv: Option<&str>) -> MediaKind {
    fn truthy(v: &str) -> bool {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no"
        )
    }
    if tv.is_some_and(truthy) {
        return MediaKind::Tv;
    }
    match movie {
        Some(v) if truthy(v) => MediaKind::Movie,
        Some(_) => MediaKind::Tv,
        None => MediaKind::Auto,
    }
}

/// Torrentio API — aggregates 24 torrent sites (TPB, 1337x, YTS, RARBG, TorrentGalaxy, etc.)
/// Default providers already return 76+ results per movie. All-providers URL doesn't add more.
/// Other Stremio addons (MediaFusion, Knightcrawler, Comet) require encrypted config URLs.
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun/sort=seeders";

// 2026-07-05: expanded 5 → 20 (ngosang/trackerslist trackers_best). More
// trackers = more peer sources = faster bootstrap on THIN/obscure swarms (the
// "peers connect but 0 bytes for 10-15s" cold-start). Also injected session-wide
// via `SessionOptions.trackers` in torrent_engine.rs (the reliable path —
// librqbit silently drops `AddTorrentOptions.trackers` on the magnet path; the
// magnet-embedded `&tr=` here + the session-level set together cover every code
// path). `pub` so torrent_engine can reuse the list.
// Research: docs/librqbit_streaming_faststart_research_2026_07_05.md.
pub const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://explodie.org:6969/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.dler.org:6969/announce",
    "udp://tracker2.dler.org:80/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker.filemail.com:6969/announce",
    "udp://tracker-udp.gbitt.info:80/announce",
    "udp://t.overflow.biz:6969/announce",
    "udp://zer0day.ch:1337/announce",
    "udp://tracker.auctor.tv:6969/announce",
    "udp://open.free-tracker.ga:6969/announce",
    "udp://tracker.ccp.ovh:6969/announce",
    "udp://tracker.publictracker.xyz:6969/announce",
    "udp://retracker01-msk-virt.corbina.net:80/announce",
    "udp://tracker.004430.xyz:1337/announce",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show: Option<ShowInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searching: Option<EpisodeRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub torrent_available: bool,
    pub results: Vec<TorrentResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShowInfo {
    pub tmdb_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    pub title: String,
    /// 2026-07-04: TMDB `original_language` (ISO 639-1, e.g. "da"/"en"/"sv").
    /// Plumbed through `do_play` → `detect_codecs` so the audio picker prefers
    /// the film's ORIGINAL-language track over an English dub — a Danish film's
    /// MULTI release plays in Danish, not the English dub the old eng-first
    /// picker grabbed (The Last Viking 2026-07-03).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_language: Option<String>,
    /// Every language TMDB says is spoken in the title (`spoken_languages`, plus
    /// `languages` for a series). Read by `original_audio_language`, which may
    /// promote one of them to `original_language`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spoken_languages: Vec<String>,
    /// What TMDB gave as `original_language`, kept only when the releases showed
    /// that the original audio is labelled by another of the title's spoken
    /// languages and `original_language` was replaced by it. Pachinko: `en`
    /// here, `ko` above. VLC is asked for this language second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb_original_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seasons: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_episode: Option<EpisodeRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_episode: Option<EpisodeRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    /// Apr 28, 2026 (Apr 29 corrected): Full TMDB poster URL, already
    /// prefixed with the image base (`https://image.tmdb.org/t/p/w500{poster_path}`).
    /// Populated at search time, persisted into `last_search.json`, plumbed
    /// through `PlayRequest.poster_url` → `CurrentStream.poster_url` →
    /// `CastMetadata` so the Default Media Receiver shows a poster + title
    /// splash on top of the playback view.  Does NOT govern overlay-mode
    /// (that's stream-type-dependent — see spela CLAUDE.md § "DMR overlay
    /// is stream-type-dependent").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    /// Runtime in minutes of what this search is FOR: the film, or the searched
    /// episode. It is what lets the ranker turn a file size into a bitrate (see
    /// `enough_mbps`). Absent when TMDB does not know it, and the ranker then
    /// applies no ceiling at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_min: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeRef {
    pub season: u32,
    pub episode: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unaired: Option<bool>,
}

/// One TVmaze episode with its air date resolved to Fredrik's local (Europe/
/// Stockholm) date. TVmaze corrects TMDB's date-only `air_date`, which lags the
/// real platform release by ~a day (Silo S03E06: TMDB=Aug 6, real Apple TV+=Aug 7).
#[derive(Debug, Clone)]
struct TvEp {
    season: u32,
    episode: u32,
    name: Option<String>,
    /// YYYY-MM-DD in Europe/Stockholm (from `airstamp`, else raw `airdate`).
    date: Option<String>,
    airstamp: Option<String>,
    explicit_airtime: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TvEpisodeIntent {
    None,
    FirstEpisode,
    LatestEpisode,
    LatestSeasonFirstEpisode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentResult {
    pub id: usize,
    pub quality: String,
    pub title: String,
    pub seeds: u32,
    pub size: String,
    pub source: String,
    pub magnet: String,
    pub info_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_index: Option<u32>,
    /// 2026-06-30: on-disk partial-download percentage (0-100) for THIS exact
    /// release, set by the /search handler (server side, where media_dir is
    /// known). `Some(pct)` with pct < 100 means a prior download of this same
    /// torrent is partly on disk; tapping it resumes (librqbit `overwrite:
    /// true`) and saves re-downloading that fraction. `None` = no partial /
    /// not computed. The web remote tints such sources green.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_pct: Option<u8>,
    /// 2026-10-04: a copy filmed in a cinema or taken off a projector feed (see
    /// `is_cam_source`). Written by the ranker for every result it ranks, so the
    /// remote can say why such a release sits where it does.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cam: bool,
    /// 2026-10-04: the year this release NAMES, when it is a different year from
    /// the film that was searched: a release of another film with the same title
    /// (see `release_year_mismatch`). Set once for a film search, when the list
    /// is fetched; never set for a series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_year: Option<u16>,
    /// 2026-10-06: the torrent's own title, Torrentio's first line (`title` is the
    /// FILE name). Kept because it names languages the file name leaves out:
    /// `... / Napisy PL`, `...S01.SweSub.1080p...`, `...WEB-DL.ITA-SPA...`. Read by
    /// `language_fit` and nothing else.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub torrent_title: String,
    /// 2026-10-06: Torrentio's own language line, decoded by
    /// `parse_torrentio_languages`: an ISO 639-1 code per flag (`ru`, `en`) and
    /// its four labels (`dubbed`, `multi-audio`, `dual-audio`, `multi-subs`).
    /// Empty when Torrentio printed no such line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    /// 2026-10-06: `Some` when the release is a DUB: tagged for another language,
    /// with the title's own language named nowhere (see `language_fit`). Holds the
    /// languages it is tagged for, upper case (`["RU"]`); empty when the release
    /// says only `DUBBED`. Written by the ranker for every result it ranks, and
    /// only when the title's original language is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dub: Option<Vec<String>>,
    /// 2026-11-07: Dolby Vision with no ordinary HDR picture underneath (profile 5), as
    /// read from the name by `dolby_vision_without_fallback`. Written by the ranker for
    /// every result it ranks, so the remote can say why such a release sits low.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dolby_vision_p5: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl TorrentResult {
    /// A result that is listed and marked but never played automatically: a cam
    /// copy, a dub, or a release of a different film. It plays only from a
    /// deliberate tap on its marked row. The play button, the one-tap rows, the
    /// fallback walk and the source race all step over it.
    pub fn plays_only_by_hand(&self) -> bool {
        self.other_year.is_some() || self.dub.is_some() || is_cam_source(&self.title)
    }
}

/// Lookup cadence is separate from schedule metadata. Positive evidence is sticky
/// for Home/background; an explicit search refreshes the actual source list.
#[derive(Clone, Copy)]
pub enum SourceCheckMode {
    Background,
    Home,
    Search,
}

#[derive(Default)]
struct EpisodeSources {
    checked: Option<Instant>,
    result: Option<std::result::Result<Vec<TorrentResult>, String>>,
    found: bool,
    last_found: Vec<TorrentResult>,
}

type SourceSlot = std::sync::Arc<tokio::sync::Mutex<EpisodeSources>>;

fn source_check_interval(mode: SourceCheckMode, age_days: i64) -> Option<Duration> {
    match mode {
        SourceCheckMode::Search => Some(Duration::from_secs(60)),
        SourceCheckMode::Home => Some(Duration::from_secs(300)),
        SourceCheckMode::Background => match age_days {
            0 => Some(Duration::from_secs(900)),
            1..=2 => Some(Duration::from_secs(3600)),
            _ => None,
        },
    }
}

fn release_age(date: &str, today: &str) -> Option<i64> {
    let parse = |s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    Some((parse(today)? - parse(date)?).num_days())
}

pub struct SearchEngine {
    client: crate::outside::Client,
    tmdb_key: String,
    mdblist_key: String,
    /// TVmaze episode lists, keyed by imdb_id (or lowercased title). 6h TTL.
    /// `None` value = TVmaze has no verified match (cached so we don't re-hit it
    /// every request — the caller keeps TMDB dates).
    tvmaze_cache: Mutex<HashMap<String, (Instant, Option<Vec<TvEp>>)>>,
    tvmaze_status_cache: Mutex<HashMap<String, (Instant, Option<String>)>>,
    episode_sources: Mutex<HashMap<String, SourceSlot>>,
    tv_details: Mutex<HashMap<u64, (Instant, Value)>>,
}

/// TMDB air-date snapshot for a followed series (slice 2b, the followed-shows
/// tracker). `seasons` = (season_number, episode_count) with specials (season 0)
/// excluded, so the handler can count "new since watched" across season boundaries.
#[derive(Debug, Clone, Serialize)]
pub struct TvStatus {
    pub name: String,
    pub poster_url: Option<String>,
    /// 16:9 landscape backdrop (w1280) for the wide home rows — sharper than a
    /// blown-up portrait poster. None → the row falls back to the poster.
    pub backdrop_url: Option<String>,
    pub status: String,
    /// (season, episode, name, air_date) of the latest AIRED episode.
    pub last_aired: Option<(u32, u32, String, String)>,
    /// (season, episode, name, air_date) of the next upcoming episode.
    pub next_episode: Option<(u32, u32, String, String)>,
    pub seasons: Vec<(u32, u32)>,
    pub source_wait: Option<String>,
}

impl SearchEngine {
    pub fn new(tmdb_key: String, mdblist_key: String) -> Self {
        Self {
            client: crate::outside::Client(reqwest::Client::new()),
            tmdb_key,
            mdblist_key,
            tvmaze_cache: Mutex::new(HashMap::new()),
            tvmaze_status_cache: Mutex::new(HashMap::new()),
            episode_sources: Mutex::new(HashMap::new()),
            tv_details: Mutex::new(HashMap::new()),
        }
    }

    async fn episode_sources(
        &self,
        imdb: &str,
        show: &ShowInfo,
        season: u32,
        episode: u32,
        mode: SourceCheckMode,
        age: i64,
    ) -> Result<Vec<TorrentResult>> {
        let key = format!("{imdb}:{season}:{episode}");
        let slot = {
            let mut cache = self.episode_sources.lock().unwrap();
            if cache.len() >= 512 && !cache.contains_key(&key) {
                // Never evict an in-flight lookup (single flight per episode).
                if let Some(old) = cache
                    .iter()
                    .find(|(_, v)| std::sync::Arc::strong_count(v) == 1)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&old);
                }
            }
            cache.entry(key).or_default().clone()
        };
        let mut entry = slot.lock().await;
        if !matches!(mode, SourceCheckMode::Search) && entry.found {
            return Ok(entry.last_found.clone());
        }
        let Some(interval) = source_check_interval(mode, age) else {
            return Ok(Vec::new());
        };
        if entry.checked.is_none_or(|at| at.elapsed() >= interval) {
            let result = self
                .torrentio_streams(imdb, show, Some(season), Some(episode))
                .await;
            tracing::info!(
                season,
                episode,
                sources = result.as_ref().ok().map(|r| r.len()),
                failed = result.is_err(),
                "episode source availability checked"
            );
            entry.checked = Some(Instant::now());
            if let Ok(results) = &result {
                if results.iter().any(|r| !r.plays_only_by_hand()) {
                    entry.found = true;
                    entry.last_found = results.clone();
                }
            }
            entry.result = Some(result.map_err(|e| e.to_string()));
        }
        entry
            .result
            .clone()
            .unwrap_or(Ok(Vec::new()))
            .map_err(|e| anyhow!(e))
    }

    /// 2026-07-14: live Rotten Tomatoes scores via MDBList (the de-facto RT-for-TV
    /// source; free key). Returns (critic %, audience %, RT deep-link). Keyed by
    /// TMDB id (spela always has it). Empty key or any error → all None (the
    /// caller falls back to curated scores / TMDB rating). Best-effort.
    async fn mdblist_rt(
        &self,
        tmdb_id: u64,
        is_tv: bool,
    ) -> (Option<u32>, Option<u32>, Option<String>) {
        if self.mdblist_key.is_empty() {
            return (None, None, None);
        }
        let media = if is_tv { "show" } else { "movie" };
        let url = format!(
            "https://api.mdblist.com/tmdb/{}/{}?apikey={}",
            media, tmdb_id, self.mdblist_key
        );
        let Ok(resp) = self.client.get(&url).send().await else {
            return (None, None, None);
        };
        let Ok(v) = resp.json::<Value>().await else {
            return (None, None, None);
        };
        let pct = |r: &Value| {
            r["value"]
                .as_u64()
                .or_else(|| r["score"].as_u64())
                .or_else(|| r["value"].as_f64().map(|f| f.round() as u64))
                .map(|x| x as u32)
        };
        let (mut critic, mut audience, mut rt_url) = (None, None, None);
        if let Some(arr) = v["ratings"].as_array() {
            for r in arr {
                match r["source"].as_str() {
                    Some("tomatoes") => {
                        critic = pct(r);
                        rt_url = r["url"].as_str().filter(|s| !s.is_empty()).map(|u| {
                            if u.starts_with("http") {
                                u.to_string()
                            } else {
                                format!("https://www.rottentomatoes.com{}", u)
                            }
                        });
                    }
                    Some("popcorn") => audience = pct(r),
                    _ => {}
                }
            }
        }
        (critic, audience, rt_url)
    }

    /// Web-remote T-4: best-effort TMDB poster for a library entry by
    /// parsed title (+ parsed year when known). Fully fail-soft — empty
    /// key / blank title / no hit / network error all yield `None`, and
    /// the SPA renders a clean titled fallback tile (AC-3.2). Snappy:
    /// returns at the FIRST hit; the extra attempts fire ONLY on a miss.
    /// Research-tuned 2026-05-18: lifts the title-only ~61% by
    /// disambiguating remakes/typos/foreign + catching TV-classified
    /// entries, all on the existing TMDB key, no new dep. Attempt order
    /// (a) `/search/movie` + `&year=` when year known (best precision),
    /// then (b) `/search/movie` no year (release-name years are often
    /// off-by-one vs TMDB `primary_release_year`), then (c)
    /// `/search/multi` (catches TMDB-as-TV / alt media; person results
    /// carry no `poster_path` so are skipped). First poster-bearing
    /// result wins; no movie-details round-trip (search hits already
    /// carry `poster_path`); does NOT touch the stabilised `tmdb_search`
    /// used by the main search/ranker path.
    pub async fn movie_poster(&self, title: &str, year: Option<u32>) -> Option<String> {
        if self.tmdb_key.is_empty() || title.trim().is_empty() {
            return None;
        }
        // Strip scene-release noise (SxxExx, resolution/source/codec/tags,
        // release-group dashes) so the TMDB query is the bare work title —
        // the dominant cause of misses (esp. TV: "Black Mirror S01 720p
        // HDTV x264" → "Black Mirror"). Boundary-only: LibraryEntry.title
        // is untouched, so play/bypass matching is unaffected.
        let cleaned = clean_title_for_tmdb(title);
        let title = if cleaned.is_empty() {
            title
        } else {
            cleaned.as_str()
        };
        let q = urlencoded(title);
        let mut urls: Vec<String> = Vec::with_capacity(3);
        if let Some(y) = year {
            urls.push(format!(
                "https://api.themoviedb.org/3/search/movie?query={}&year={}&api_key={}",
                q, y, self.tmdb_key
            ));
        }
        urls.push(format!(
            "https://api.themoviedb.org/3/search/movie?query={}&api_key={}",
            q, self.tmdb_key
        ));
        urls.push(format!(
            "https://api.themoviedb.org/3/search/multi?query={}&api_key={}",
            q, self.tmdb_key
        ));
        // Relaxed last-resort tiers — TMDB does NOT Levenshtein-correct
        // internal-char typos ("American Psyco" → 0 results for every
        // form above), so broaden the QUERY (typo is usually not in the
        // first word) and let the similarity scorer pick the right film
        // from the wider candidate set. Only reached on a miss (no STRONG
        // early-out), so the 51 happy-path stays 1 call / snappy.
        let words: Vec<&str> = title.split_whitespace().collect();
        if words.len() >= 2 {
            let head = urlencoded(&words[..words.len() - 1].join(" ")); // drop last word
            let first = urlencoded(words[0]); // first word only
            if let Some(y) = year {
                urls.push(format!(
                    "https://api.themoviedb.org/3/search/movie?query={}&year={}&api_key={}",
                    head, y, self.tmdb_key
                ));
                urls.push(format!(
                    "https://api.themoviedb.org/3/search/movie?query={}&year={}&api_key={}",
                    first, y, self.tmdb_key
                ));
            }
            urls.push(format!(
                "https://api.themoviedb.org/3/search/multi?query={}&api_key={}",
                head, self.tmdb_key
            ));
        }
        // Score candidates by token containment (fraction of query words
        // that fuzzy-appear in the candidate title) instead of blindly
        // taking the first poster-bearing hit. Token-level — NOT
        // whole-string Levenshtein, which over-penalises legitimate
        // length differences (release-cleaned "Lord Of The Rings
        // Fellowship" vs TMDB "The Lord of the Rings: The Fellowship of
        // the Ring" is a CORRECT subset, not a mismatch). Per-word fuzzy
        // matching still recovers typos ("psyco"~"psycho"). This both
        // lifts recall AND fixes a latent bug — a typo'd query that
        // fuzzy-returned a *wrong* film with a poster used to yield that
        // wrong poster; below ACCEPT we now return None (titled fallback,
        // AC-3.2, is strictly better than a confidently-wrong poster).
        // Snappy: a full-containment hit (== STRONG) early-returns and
        // skips the remaining attempts, so the common case is 1 call.
        // ACCEPT is intentionally a hair above zero: take the BEST-overlap
        // poster across all attempts, rejecting only true zero-overlap
        // garbage. This preserves blind-first recall (best-of >= first-of)
        // while adding typo recovery + better selection — per the user's
        // stated priority (more posters), not a stricter rejection.
        const STRONG: f32 = 1.0;
        const ACCEPT: f32 = 0.01;
        let want = title_norm(title);
        let mut best: Option<(f32, String)> = None;
        for url in urls {
            let Ok(resp) = self.client.get(&url).send().await else {
                continue;
            };
            let Ok(v) = resp.json::<Value>().await else {
                continue;
            };
            let Some(arr) = v["results"].as_array() else {
                continue;
            };
            for item in arr {
                let Some(poster) = tmdb_poster_url(item["poster_path"].as_str()) else {
                    continue;
                };
                let cand = item["title"]
                    .as_str()
                    .or_else(|| item["name"].as_str())
                    .or_else(|| item["original_title"].as_str())
                    .unwrap_or("");
                let s = title_token_score(&want, &title_norm(cand));
                if s >= STRONG {
                    return Some(poster);
                }
                if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, poster));
                }
            }
        }
        best.filter(|(s, _)| *s >= ACCEPT).map(|(_, p)| p)
    }

    /// 2026-07-13 (slice 5 / To-Watch view): RICH metadata for a watchlist title
    /// (movie OR tv), backing the cached `/title-meta` endpoint. Finds the best
    /// TMDB match (best-overlap scoring), then fetches the DETAIL endpoint for
    /// the full field set. Returns a JSON object (empty `{}` on no match) with:
    /// `poster_url`, `year` (a RANGE for series: "2014–2022" / "2014–present"),
    /// `genres` (real TMDB names), `tmdb` (vote_average 0–10), `status`,
    /// `seasons`, `episodes`, `runtime`, `overview`. Two TMDB calls, then cached.
    /// Resolve an IMDb id → (tmdb_id, is_tv) via TMDB's `/find` endpoint. Bulletproof:
    /// an IMDb id maps to exactly one title, so there is no fuzzy matching to get wrong.
    /// Returns the first tv result, else the first movie result. `None` on error / miss.
    async fn tmdb_find_by_imdb(&self, imdb: &str) -> Option<(u64, bool)> {
        if self.tmdb_key.is_empty() {
            return None;
        }
        let url = format!(
            "https://api.themoviedb.org/3/find/{}?external_source=imdb_id&api_key={}",
            urlencoded(imdb),
            self.tmdb_key
        );
        let v = self
            .client
            .get(&url)
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()?;
        if let Some(id) = v["tv_results"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|r| r["id"].as_u64())
        {
            return Some((id, true));
        }
        if let Some(id) = v["movie_results"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|r| r["id"].as_u64())
        {
            return Some((id, false));
        }
        None
    }

    /// TMDB ids from `/discover` for the fresh list, in TMDB's order. Errors never carry
    /// the URL, which holds the key.
    pub async fn discover_ids(
        &self,
        is_tv: bool,
        filters: &[(&str, String)],
        pages: u32,
    ) -> Result<Vec<u64>, String> {
        let kind = if is_tv { "tv" } else { "movie" };
        let mut ids = Vec::new();
        for page in 1..=pages {
            let reply: Value = self
                .client
                .get(format!("https://api.themoviedb.org/3/discover/{kind}"))
                .query(filters)
                .query(&[
                    ("page", page.to_string()),
                    ("api_key", self.tmdb_key.clone()),
                ])
                .timeout(std::time::Duration::from_secs(20))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("TMDB did not answer: {}", e.without_url()))?
                .json()
                .await
                .map_err(|e| format!("TMDB did not answer: {}", e.without_url()))?;
            ids.extend(
                reply["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r["id"].as_u64()),
            );
            if u64::from(page) >= reply["total_pages"].as_u64().unwrap_or(0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
        Ok(ids)
    }

    /// MDBList's batch lookup, 200 titles a request: ratings for each.
    pub async fn mdblist_batch(&self, is_tv: bool, ids: &[u64]) -> Result<Vec<Value>, String> {
        if self.mdblist_key.is_empty() {
            return Err("no MDBList key, so no Rotten Tomatoes scores".into());
        }
        let kind = if is_tv { "show" } else { "movie" };
        let mut all = Vec::new();
        for chunk in ids.chunks(200) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let reply: Value = self
                .client
                .post(format!("https://api.mdblist.com/tmdb/{kind}"))
                .query(&[("apikey", &self.mdblist_key)])
                .header(reqwest::header::USER_AGENT, crate::fresh::USER_AGENT)
                .json(&json!({ "ids": ids }))
                .timeout(std::time::Duration::from_secs(40))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("MDBList did not answer: {}", e.without_url()))?
                .json()
                .await
                .map_err(|e| format!("MDBList did not answer: {}", e.without_url()))?;
            match reply {
                Value::Array(titles) => all.extend(titles),
                _ => return Err("MDBList sent no list of titles".into()),
            }
        }
        Ok(all)
    }

    /// The digital release date MDBList holds for a film, for when TMDB has none.
    pub async fn mdblist_digital_date(&self, tmdb_id: u64) -> Option<String> {
        let reply: Value = self
            .client
            .get(format!("https://api.mdblist.com/tmdb/movie/{tmdb_id}"))
            .query(&[("apikey", &self.mdblist_key)])
            .header(reqwest::header::USER_AGENT, crate::fresh::USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        reply["released_digital"].as_str().map(String::from)
    }

    /// One title's TMDB details, with the people who made it and its release dates.
    pub async fn fresh_details(&self, tmdb_id: u64, is_tv: bool) -> Option<Lookup> {
        let kind = if is_tv { "tv" } else { "movie" };
        let details: Value = self
            .client
            .get(format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}"))
            .query(&[
                ("api_key", self.tmdb_key.as_str()),
                ("append_to_response", "external_ids,credits,release_dates"),
            ])
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        lookup_from_details(&details, is_tv)
    }

    pub async fn title_meta(
        &self,
        title: &str,
        is_tv: bool,
        // True when the caller cannot say film-vs-series and wants it resolved.
        auto_kind: bool,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
        year: Option<u32>,
    ) -> Value {
        if self.tmdb_key.is_empty() {
            return json!({});
        }
        // Resolve to a concrete (kind, id). ID-FIRST: when the caller already knows the
        // exact TMDB or IMDb id (recs + search results carry them), resolve by id and
        // SKIP the ambiguous title search entirely — no same-title / wrong-year / wrong-
        // media mismatch is possible. Only when NO id is known do we title-search,
        // disambiguated by the shared year+votes+extra-word scorer
        // (`pick_best_tmdb_candidate`) with the caller's `year` — the same comparator the
        // search path uses, so "The Curse" + 2023 + tv resolves the Fielder series, not
        // the 1999 movie or the 2022 comedy.
        let mut kind = if is_tv { "tv" } else { "movie" };
        // MEDIA TYPE UNKNOWN (`media_type=auto`): the caller has no id AND cannot say
        // whether this is a film or a series — the watch-ledger's case, where a show
        // marked at SHOW level carries no `SxxExx` to infer from. Without this rung the
        // typed search below locks to `movie` and confidently returns a DIFFERENT title
        // (Station Eleven resolved to an unrelated 2013 film, 85 min). Multi-search
        // settles the type first, via the same shared scorer, exactly as the imdb rung
        // corrects it — and `kind` then flows into year + RT, per the 2026-08-22 lesson
        // that a resolved media type must SHADOW the caller's assumption (`12e1ff0`).
        if auto_kind && tmdb_id.is_none() && imdb_id.map(str::trim).unwrap_or("").is_empty() {
            if let Ok(detected) = self.tmdb_auto_detect(title).await {
                kind = if detected == "tv" { "tv" } else { "movie" };
            }
        }
        let id: u64 = if let Some(tid) = tmdb_id.filter(|t| *t > 0) {
            tid
        } else if let Some((fid, ftv)) = match imdb_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(imdb) => self.tmdb_find_by_imdb(imdb).await,
            None => None,
        } {
            kind = if ftv { "tv" } else { "movie" };
            fid
        } else {
            let cleaned = clean_title_for_tmdb(title);
            let title = if cleaned.is_empty() {
                title
            } else {
                cleaned.as_str()
            };
            if title.trim().is_empty() {
                return json!({});
            }
            let q = urlencoded(title);
            // Typed search, then a shortened multi query as a fallback.
            let words: Vec<&str> = title.split_whitespace().collect();
            let mut urls = vec![format!(
                "https://api.themoviedb.org/3/search/{}?query={}&api_key={}",
                kind, q, self.tmdb_key
            )];
            if words.len() >= 2 {
                let head = urlencoded(&words[..words.len() - 1].join(" "));
                urls.push(format!(
                    "https://api.themoviedb.org/3/search/{}?query={}&api_key={}",
                    kind, head, self.tmdb_key
                ));
            }
            let want = title_norm(title);
            let mut candidates: Vec<Value> = Vec::new();
            for url in &urls {
                let Ok(resp) = self.client.get(url).send().await else {
                    continue;
                };
                let Ok(v) = resp.json::<Value>().await else {
                    continue;
                };
                if let Some(arr) = v["results"].as_array() {
                    candidates.extend(
                        arr.iter()
                            .filter(|it| it["id"].as_u64().unwrap_or(0) > 0)
                            .cloned(),
                    );
                }
                // An exact-title hit is present → the fallback query can't do better.
                if candidates.iter().any(|it| {
                    let n = it["title"]
                        .as_str()
                        .or_else(|| it["name"].as_str())
                        .unwrap_or("");
                    title_norm(n) == want
                }) {
                    break;
                }
            }
            let refs: Vec<&Value> = candidates.iter().collect();
            // Confident pick via the shared scorer; else fall back to the first result
            // (old behavior) so a genuinely-ambiguous no-year query still returns SOMETHING.
            let picked = pick_best_tmdb_candidate(&refs, title, year)
                .or_else(|| refs.first().map(|v| (**v).clone()));
            match picked {
                Some(best) => best["id"].as_u64().unwrap_or(0),
                None => return json!({}),
            }
        };
        if id == 0 {
            return json!({});
        }
        // Media type may have been CORRECTED during resolution (an IMDb id that
        // resolves to a TV series when the caller passed no `tv=1`). Everything below —
        // the detail fetch, the year computation, and the RT lookup — must use the
        // RESOLVED media type, not the caller's original `is_tv`. Shadow it so no
        // downstream use can read the stale flag (the bug that returned null rt/year for
        // TV titles resolved by imdb_id).
        let is_tv = kind == "tv";
        // Detail endpoint — the full field set.
        let durl = format!(
            "https://api.themoviedb.org/3/{}/{}?api_key={}&append_to_response=external_ids",
            kind, id, self.tmdb_key
        );
        let Ok(resp) = self.client.get(&durl).send().await else {
            return json!({});
        };
        let Ok(d) = resp.json::<Value>().await else {
            return json!({});
        };
        let poster = tmdb_poster_url(d["poster_path"].as_str());
        let backdrop = tmdb_backdrop_url(d["backdrop_path"].as_str());
        let genres: Vec<String> = d["genres"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| g["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let tmdb = d["vote_average"].as_f64().filter(|v| *v > 0.0);
        let overview = d["overview"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
        let status = d["status"].as_str().map(String::from);
        // TVmaze is only asked about series, and only for the state TMDB cannot express.
        // Its answer is cached 6h and the whole payload is cached for 30 days, so this
        // costs about one request per show per month.
        let status_label = if is_tv {
            let tvm = self
                .tvmaze_show_status(title, d["external_ids"]["imdb_id"].as_str())
                .await;
            crate::show_notes::describe_status(status.as_deref(), tvm.as_deref())
        } else {
            None
        };
        let year = if is_tv {
            let first = d["first_air_date"].as_str().and_then(|s| s.get(0..4));
            let last = d["last_air_date"].as_str().and_then(|s| s.get(0..4));
            let ongoing = matches!(
                d["status"].as_str(),
                Some("Returning Series") | Some("In Production") | Some("Planned")
            );
            match (first, last) {
                (Some(f), _) if ongoing => format!("{}\u{2013}present", f),
                (Some(f), Some(l)) if f != l => format!("{}\u{2013}{}", f, l),
                (Some(f), _) => f.to_string(),
                _ => String::new(),
            }
        } else {
            d["release_date"]
                .as_str()
                .and_then(|s| s.get(0..4))
                .unwrap_or("")
                .to_string()
        };
        let seasons = d["number_of_seasons"].as_u64();
        let episodes = d["number_of_episodes"].as_u64();
        let runtime = d["runtime"].as_u64().or_else(|| {
            d["episode_run_time"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_u64())
        });
        let (rt, rt_audience, rt_url) = self.mdblist_rt(id, is_tv).await;
        let trailer_key = self.tmdb_trailer_key(kind, id).await;
        json!({
            // The IMDb id makes every LATER lookup for this title ID-first, which is the
            // mismatch-proof path — a caller that stores it never re-runs the ambiguous
            // title search that resolved Station Eleven to an unrelated 2013 film.
            "tmdb_id": id,
            "title": d["name"].as_str().or_else(|| d["title"].as_str()),
            "imdb_id": d["external_ids"]["imdb_id"].as_str(),
            "trailer_key": trailer_key,
            "poster_url": poster,
            "backdrop_url": backdrop,
            "rt": rt,
            "rt_audience": rt_audience,
            "rt_url": rt_url,
            "year": if year.is_empty() { Value::Null } else { Value::String(year) },
            "genres": genres,
            "media_type": kind,
            // Needed by the library→VLC playlist to pick the ORIGINAL-language audio
            // track ("never a dub"); the search path already had it via ShowInfo.
            "original_language": d["original_language"].as_str(),
            "tmdb": tmdb,
            "status": status,
            // The one word a viewer wants: Returning / Ended / Cancelled / Renewal
            // undecided. TMDB alone cannot say "aired, no decision yet"; TVmaze can.
            "status_label": status_label,
            "seasons": seasons,
            "episodes": episodes,
            "runtime": runtime,
            "overview": overview,
        })
    }

    pub async fn search(
        &self,
        query: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<SearchResult> {
        if self.tmdb_key.is_empty() {
            return Ok(SearchResult {
                query: query.into(),
                show: None,
                searching: None,
                error: Some("TMDB_API_KEY not set. Get one free at themoviedb.org".into()),
                torrent_available: false,
                results: vec![],
            });
        }

        // Parse inline season/episode markers like "S05E06", "5x06", or
        // "season 5 episode 6" out of the query string. Explicit
        // --season/--episode CLI flags WIN over parsed markers.
        //
        // May 6, 2026 incident (the "endlessly proud about streaming"
        // loop): Ruby's Gemini tool-loop issued
        // `spela search "The Boys S05E06"` (no flags); TMDB choked on
        // the marker; search returned empty (52 chars); Ruby narrated
        // success anyway because she'd sometimes hit the working
        // `--season N --episode M` form on a retry. Result: 6
        // contradictory "now streaming" / "hasn't surfaced" claims in
        // 97 seconds. Pre-parsing the marker on the engine side makes
        // the natural-language form work first time, every time.
        let (cleaned_query, parsed_season, parsed_episode) = parse_episode_markers(query);
        let (cleaned_query, tv_episode_intent) = if kind == MediaKind::Movie {
            (cleaned_query, TvEpisodeIntent::None)
        } else {
            parse_tv_episode_intent(&cleaned_query)
        };
        let q_owned: String;
        let q: &str = if parsed_season.is_some()
            || parsed_episode.is_some()
            || tv_episode_intent != TvEpisodeIntent::None
        {
            q_owned = cleaned_query;
            &q_owned
        } else {
            query
        };
        let final_season = season.or(parsed_season);
        let final_episode = episode.or(parsed_episode);

        if kind == MediaKind::Movie {
            self.search_movie(q).await
        } else if kind == MediaKind::Tv || final_season.is_some() || final_episode.is_some() {
            // The caller SAID tv, or an explicit season/episode proves it. Either way the
            // media type is known and the server does not get to guess.
            self.search_tv(q, final_season, final_episode, tv_episode_intent)
                .await
        } else {
            // Auto-detect: use TMDB multi-search to determine if it's a movie or TV show
            match self.tmdb_auto_detect(q).await {
                Ok(media_type) if media_type == "movie" => {
                    tracing::info!("Auto-detected '{}' as movie (TMDB multi-search)", q);
                    self.search_movie(q).await
                }
                _ => {
                    // Default to TV, or if auto-detect found "tv"
                    self.search_tv(q, final_season, final_episode, tv_episode_intent)
                        .await
                }
            }
        }
    }

    /// Use TMDB's /search/multi endpoint to detect whether a query is a movie or TV show.
    ///
    /// 2026-06-09 fix (TODO entry R, `dotfiles/TODO.md`): previously picked
    /// the FIRST non-person result, which fails on short queries — TMDB's
    /// popularity ordering surfaced unrelated noise (canonical bug:
    /// `Spring` → `Send Help (2024)` instead of `Spring (2014)`). Now scores
    /// every candidate by token-similarity + year + vote_count, and returns
    /// the media_type of the BEST candidate. If no candidate clears the
    /// confidence floor, falls back to the first non-person result (old
    /// behavior) so we never regress on genuine zero-overlap cases.
    /// Best YouTube trailer key for a resolved (kind, id), or None.
    ///
    /// Preference order is deliberate: an OFFICIAL Trailer beats an unofficial one,
    /// and any Trailer beats a Teaser — a teaser tells you almost nothing about
    /// whether you want to watch the thing, which is the entire point of showing it.
    /// Non-YouTube sites are skipped because the player embed is YouTube-specific.
    /// Best-effort: any failure yields None and the UI simply omits the affordance.
    async fn tmdb_trailer_key(&self, kind: &str, id: u64) -> Option<String> {
        let url = format!(
            "https://api.themoviedb.org/3/{}/{}/videos?api_key={}",
            kind, id, self.tmdb_key
        );
        let resp: Value = self.client.get(&url).send().await.ok()?.json().await.ok()?;
        let vids = resp["results"].as_array()?;
        let score = |v: &Value| -> i32 {
            if v["site"].as_str() != Some("YouTube") {
                return -1;
            }
            let official = v["official"].as_bool().unwrap_or(false);
            match v["type"].as_str() {
                Some("Trailer") => {
                    if official {
                        4
                    } else {
                        3
                    }
                }
                Some("Teaser") => {
                    if official {
                        2
                    } else {
                        1
                    }
                }
                _ => 0,
            }
        };
        vids.iter()
            .filter(|v| score(v) > 0)
            .max_by_key(|v| score(v))
            .and_then(|v| v["key"].as_str())
            .map(str::to_string)
    }

    async fn tmdb_auto_detect(&self, query: &str) -> Result<String> {
        let (q_clean, q_year) = extract_year_from_query(query);
        let api_q = if q_clean.is_empty() { query } else { &q_clean };
        let url = format!(
            "https://api.themoviedb.org/3/search/multi?query={}&api_key={}",
            urlencoded(api_q),
            self.tmdb_key
        );
        let resp: Value = self.client.get(&url).send().await?.json().await?;
        let results = resp["results"]
            .as_array()
            .ok_or_else(|| anyhow!("No multi-search results"))?;

        // Filter to movie/tv (skip "person"), then score-then-pick.
        let candidates: Vec<&Value> = results
            .iter()
            .filter(|r| matches!(r["media_type"].as_str(), Some("movie") | Some("tv")))
            .collect();
        if let Some(best) = pick_best_tmdb_candidate(&candidates, api_q, q_year) {
            let mt = best["media_type"]
                .as_str()
                .ok_or_else(|| anyhow!("Best multi-search candidate missing media_type"))?;
            return Ok(mt.to_string());
        }
        // Fallback: confident-pick failed; preserve old "first non-person" behavior
        // so genuinely ambiguous queries still return SOMETHING.
        if let Some(first) = candidates.first() {
            if let Some(mt) = first["media_type"].as_str() {
                return Ok(mt.to_string());
            }
        }
        Err(anyhow!("No movie or TV result found"))
    }

    async fn search_tv(
        &self,
        query: &str,
        season: Option<u32>,
        episode: Option<u32>,
        intent: TvEpisodeIntent,
    ) -> Result<SearchResult> {
        // Step 1: TMDB search
        let tmdb = self.tmdb_search(query, "tv").await?;
        let tmdb_id = tmdb["id"]
            .as_u64()
            .ok_or_else(|| anyhow!("No TV show found for \"{}\"", query))?;

        // Step 2: Get details + IMDB ID
        let detail = self.tmdb_tv_details(tmdb_id).await?;
        let imdb_id = detail["external_ids"]["imdb_id"].as_str().map(String::from);

        let mut show_info = ShowInfo {
            tmdb_id,
            imdb_id: imdb_id.clone(),
            title: detail["name"].as_str().unwrap_or("Unknown").into(),
            original_language: detail["original_language"].as_str().map(String::from),
            spoken_languages: tmdb_spoken_languages(&detail),
            tmdb_original_language: None,
            seasons: detail["number_of_seasons"].as_u64().map(|n| n as u32),
            status: detail["status"].as_str().map(String::from),
            latest_episode: extract_episode(&detail["last_episode_to_air"]),
            next_episode: extract_episode(&detail["next_episode_to_air"]),
            release_date: None,
            overview: None,
            poster_url: tmdb_poster_url(detail["poster_path"].as_str()),
            runtime_min: None, // set below, once the searched episode is known
        };

        let imdb_id = match &show_info.imdb_id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => {
                return Ok(SearchResult {
                    query: query.into(),
                    show: Some(show_info),
                    searching: None,
                    error: Some("No IMDB ID found for this show".into()),
                    torrent_available: false,
                    results: vec![],
                })
            }
        };

        // TVmaze accurate air dates (corrects TMDB's date-only lag + a just-aired
        // episode TMDB hasn't caught up to). Fetched ONCE, reused for latest/next +
        // the searched episode's date below. None → keep TMDB's values.
        let today = sthlm_today();
        let tvmaze = self
            .tvmaze_episodes(&show_info.title, Some(imdb_id.as_str()))
            .await;
        if let Some(eps) = &tvmaze {
            let (last, next) = tvmaze_pick(eps, &today);
            if eps.iter().any(|ep| ep.date.is_some()) {
                show_info.latest_episode = last;
                show_info.next_episode = next;
            }
        }

        let (s, e) = episode_to_search(season, episode, intent, show_info.latest_episode.as_ref());

        // Episode name + air date (for the card, and the unaired guard). A future
        // air_date means the episode isn't out yet: skip Torrentio entirely — its
        // only "results" for an unaired episode are mislabeled junk the title-filter
        // would reject anyway (the S04E03 "no worky" incident, 2026-08-02) — and let
        // the UI show "Airs <date>" instead of a dead Play button.
        let (mut ep_name, mut ep_air, ep_runtime) =
            self.episode_detail(tmdb_id, s, e).await.unwrap_or_default();
        // The episode's own runtime where TMDB has it; else the show's usual
        // episode length; else the last aired episode's. A double-length finale
        // is exactly the case where the first differs from the other two.
        show_info.runtime_min = ep_runtime
            .or_else(|| plausible_runtime_min(detail["episode_run_time"][0].as_u64()))
            .or_else(|| plausible_runtime_min(detail["last_episode_to_air"]["runtime"].as_u64()));
        // Correct the searched episode's air date from TVmaze (Silo E06: TMDB=Aug 6 →
        // real Aug 7), so the unaired guard + "Airs <date>" line reflect reality.
        if let Some(eps) = &tvmaze {
            if let Some((tv_name, tv_date)) = tvmaze_date_for(eps, s, e) {
                if let Some(d) = tv_date {
                    ep_air = d;
                }
                if ep_name.is_empty() {
                    if let Some(n) = tv_name {
                        ep_name = n;
                    }
                }
            }
        }
        let mut unaired = tvmaze
            .as_ref()
            .and_then(|eps| {
                eps.iter()
                    .find(|ep| ep.season == s && ep.episode == e && ep.date.is_some())
            })
            .map(|ep| episode_is_future(ep, &sthlm_today(), chrono::Utc::now().timestamp()))
            .unwrap_or_else(|| is_future_date(&ep_air));

        // Step 3: Torrentio lookup (filtered by show title to drop spurious
        // cross-show results — the Apr 15 "French Chef for The Boys S05E03"
        // incident). Future dates are gated; release-day timestamps never prevent
        // checking for sources that may already exist.
        let results = if is_future_date(&ep_air) {
            Vec::new()
        } else {
            self.episode_sources(
                &imdb_id,
                &show_info,
                s,
                e,
                SourceCheckMode::Search,
                release_age(&ep_air, &today).unwrap_or(0),
            )
            .await?
        };
        show_info.adopt_original_audio_language(&results);
        if results.iter().any(|r| !r.plays_only_by_hand()) {
            unaired = false;
        }
        if let Some(eps) = &tvmaze {
            let mut evidence = HashMap::new();
            if !is_future_date(&ep_air)
                && release_age(&ep_air, &today).is_some_and(|age| (0..=2).contains(&age))
            {
                evidence.insert(
                    (s, e),
                    if results.iter().any(|r| !r.plays_only_by_hand()) {
                        "available"
                    } else {
                        "awaiting_sources"
                    },
                );
            }
            let (last, next) =
                tvmaze_pick_with_sources(eps, &today, chrono::Utc::now().timestamp(), &evidence);
            if eps.iter().any(|ep| ep.date.is_some()) {
                show_info.latest_episode = last;
                show_info.next_episode = next;
            }
        }
        Ok(SearchResult {
            query: query.into(),
            show: Some(show_info),
            searching: Some(EpisodeRef {
                season: s,
                episode: e,
                name: (!ep_name.is_empty()).then_some(ep_name),
                air_date: (!ep_air.is_empty()).then_some(ep_air),
                unaired: Some(unaired),
            }),
            error: None,
            torrent_available: !results.is_empty(),
            results,
        })
    }

    async fn search_movie(&self, query: &str) -> Result<SearchResult> {
        let tmdb = self.tmdb_search(query, "movie").await?;
        let tmdb_id = tmdb["id"]
            .as_u64()
            .ok_or_else(|| anyhow!("No movie found for \"{}\"", query))?;

        let detail = self.tmdb_movie_details(tmdb_id).await?;
        let imdb_id = detail["external_ids"]["imdb_id"]
            .as_str()
            .or_else(|| detail["imdb_id"].as_str())
            .map(String::from);

        let mut show_info = ShowInfo {
            tmdb_id,
            imdb_id: imdb_id.clone(),
            title: detail["title"].as_str().unwrap_or("Unknown").into(),
            original_language: detail["original_language"].as_str().map(String::from),
            spoken_languages: tmdb_spoken_languages(&detail),
            tmdb_original_language: None,
            seasons: None,
            status: None,
            latest_episode: None,
            next_episode: None,
            release_date: detail["release_date"].as_str().map(String::from),
            overview: detail["overview"]
                .as_str()
                .map(|s| s.chars().take(200).collect()),
            poster_url: tmdb_poster_url(detail["poster_path"].as_str()),
            runtime_min: plausible_runtime_min(detail["runtime"].as_u64()),
        };

        let imdb_id = match &show_info.imdb_id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => {
                return Ok(SearchResult {
                    query: query.into(),
                    show: Some(show_info),
                    searching: None,
                    error: Some("No IMDB ID".into()),
                    torrent_available: false,
                    results: vec![],
                })
            }
        };

        // A film that has not been released has no real source: whatever Torrentio
        // lists under its id is another film or a fake. Same guard as an unaired
        // episode, and for the same reason. Anchor 2026-10-04: Street Fighter
        // (2026, out 13 October) returned the 1994 film and a 360p "Official Full
        // Movie" upload, and the play button would have played the first.
        let unreleased = show_info
            .release_date
            .as_deref()
            .is_some_and(is_future_date);
        let results = if unreleased {
            Vec::new()
        } else {
            self.torrentio_streams(&imdb_id, &show_info, None, None)
                .await?
        };
        show_info.adopt_original_audio_language(&results);
        Ok(SearchResult {
            query: query.into(),
            show: Some(show_info),
            searching: None,
            error: None,
            torrent_available: !results.is_empty(),
            results,
        })
    }

    /// Typed TMDB search (`/search/movie` or `/search/tv`).
    ///
    /// 2026-06-09 fix (TODO entry R): previously picked `results.first()`,
    /// which is wrong for short queries because TMDB orders by popularity
    /// regardless of title match. Now strips year from query (passes via
    /// `&year=` / `&first_air_date_year=` for precision), then scores every
    /// candidate by token-similarity + year + vote_count and picks the
    /// best. Falls back to first result if no candidate clears the floor,
    /// preserving old behavior for genuine zero-overlap cases.
    async fn tmdb_search(&self, query: &str, media_type: &str) -> Result<Value> {
        // A year-shaped number in a query is a release year OR part of the title,
        // and nothing in the query says which. Reading it as a year alone made
        // "Blade Runner 2049", "Wonder Woman 1984" and "Death Race 2000"
        // unfindable (no film named "Blade Runner" came out in 2049), and sent
        // "1917" to a film released in 1917. So both readings are asked and
        // `choose_tmdb_match` decides. One extra request, only when a year-shaped
        // number is present. (2026-10-04)
        let readings = query_readings(query);
        let mut found: Vec<Vec<Value>> = Vec::with_capacity(readings.len());
        for (title, year) in &readings {
            // TMDB's typed search accepts a year filter — use it when extractable.
            // `/search/movie` uses `&year=` (primary_release_year);
            // `/search/tv`    uses `&first_air_date_year=`.
            let year_param = match (year, media_type) {
                (Some(y), "movie") => format!("&year={}", y),
                (Some(y), "tv") => format!("&first_air_date_year={}", y),
                _ => String::new(),
            };
            let url = format!(
                "https://api.themoviedb.org/3/search/{}?query={}{}&api_key={}",
                media_type,
                urlencoded(title),
                year_param,
                self.tmdb_key
            );
            let resp: Value = self.client.get(&url).send().await?.json().await?;
            found.push(resp["results"].as_array().cloned().unwrap_or_default());
        }
        choose_tmdb_match(&readings, &found)
            .ok_or_else(|| anyhow!("No {} found for \"{}\"", media_type, query))
    }

    async fn tmdb_tv_details(&self, tmdb_id: u64) -> Result<Value> {
        let url = format!(
            "https://api.themoviedb.org/3/tv/{}?api_key={}&append_to_response=external_ids",
            tmdb_id, self.tmdb_key
        );
        Ok(self.client.get(&url).send().await?.json().await?)
    }

    async fn tmdb_movie_details(&self, tmdb_id: u64) -> Result<Value> {
        let url = format!(
            "https://api.themoviedb.org/3/movie/{}?api_key={}&append_to_response=external_ids",
            tmdb_id, self.tmdb_key
        );
        Ok(self.client.get(&url).send().await?.json().await?)
    }

    async fn torrentio_streams(
        &self,
        imdb_id: &str,
        show: &ShowInfo,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<TorrentResult>> {
        let show_title = show.title.as_str();
        let original_language = show.original_language.as_deref();
        let runtime_min = show.runtime_min;
        let path = match (season, episode) {
            (Some(s), Some(e)) => format!("stream/series/{}:{}:{}.json", imdb_id, s, e),
            _ => format!("stream/movie/{}.json", imdb_id),
        };
        let url = format!("{}/{}", TORRENTIO_BASE, path);

        // Torrentio is a Cloudflare-fronted community service that intermittently
        // returns 522/523 (origin down) or an HTML rate-limit page instead of JSON.
        // A hard `.json()?` here propagated reqwest's opaque "error decoding response
        // body" that blanked the WHOLE search (2026-08-05: "oxygen" → Torrentio 522).
        // Retry the transient failure ONCE, then surface a CLEAR message so the remote
        // shows "temporarily unavailable, try again" rather than a cryptic error. A hung
        // Cloudflare 522 can hold the connection 20-50s, so a per-attempt 8s timeout is
        // MANDATORY — without it the retries stack into a minute-plus hang (observed
        // 2026-08-05: http=000 at 45s). Fail fast, tell the user, let them retry.
        const TORRENTIO_ATTEMPTS: u32 = 2;
        let mut parsed: Option<Value> = None;
        let mut last_status = String::from("no response");
        for attempt in 0..TORRENTIO_ATTEMPTS {
            match self
                .client
                .get(&url)
                .header("User-Agent", "spela/2.0")
                .timeout(std::time::Duration::from_secs(8))
                .send()
                .await
            {
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().await.unwrap_or_default();
                    match serde_json::from_str::<Value>(&body) {
                        Ok(v) if status.is_success() && v["streams"].is_array() => {
                            parsed = Some(v);
                            break;
                        }
                        _ => {
                            last_status = format!("HTTP {}", status.as_u16());
                            tracing::warn!(
                                "torrentio non-JSON (attempt {}/{}, {}): {:.80}",
                                attempt + 1,
                                TORRENTIO_ATTEMPTS,
                                status,
                                body.replace('\n', " ")
                            );
                        }
                    }
                }
                Err(e) => {
                    last_status = if e.is_timeout() {
                        "timed out".to_string()
                    } else {
                        e.to_string()
                    };
                    tracing::warn!(
                        "torrentio request failed (attempt {}/{}): {}",
                        attempt + 1,
                        TORRENTIO_ATTEMPTS,
                        e
                    );
                }
            }
            if attempt + 1 < TORRENTIO_ATTEMPTS {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
        }
        let resp = parsed.ok_or_else(|| {
            anyhow!(
                "Torrentio is temporarily unavailable ({}) — the torrent index is rate-limiting or down. Try again in a moment.",
                last_status
            )
        })?;

        let results = torrent_results_from_streams(&resp);

        // Filter spurious cross-show results BEFORE ranking, so result IDs
        // assigned by rank_results_mut reflect only legitimate matches.
        // Apr 15 incident: Torrentio returned "The.French.Chef.Season.05.03of20"
        // as a top-seeded candidate for a `The Boys` S05E03 query (IMDb-ID
        // routed, no cross-show data should have been possible — but it was).
        let mut results = filter_results_by_show_title(results, show_title);
        // A film's releases name its year. One naming a different year is another
        // film with the same title; mark it, and the ranker and the play paths do
        // the rest. A series has no single year (`release_date` is a film field).
        if let Some(year) = film_year(show.release_date.as_deref()) {
            for r in results.iter_mut() {
                r.other_year = release_year_mismatch(&r.title, show_title, year);
            }
        }
        // The language the original audio is labelled by, when the releases show
        // it is not TMDB's `original_language` (Pachinko). The caller repeats this
        // on the same list to update the show; here it decides what is a dub.
        let audio = original_audio_language(original_language, &show.spoken_languages, &results);
        rank_results_mut_opts(
            &mut results,
            RankOpts {
                transcoding: true,
                original_language: audio.as_deref().or(original_language),
                pref: QualityPref::Auto,
                runtime_min,
            },
        );
        // The WHOLE ranked list goes back; the caller cuts it with
        // `truncate_ranked` after ITS last ranking. Cutting here cut by the
        // transcoding order, which puts 2160p last and the fattest file first,
        // so on a title with more releases than the cap a native target could
        // never be offered a 4K, and a preference re-rank only reordered those forty.
        // 2026-07-13 raised the cap from 8 to 40 for exactly this and it held
        // until a film arrived with 166 releases (2026-10-03).
        Ok(results)
    }

    /// TMDB air-date status for a followed series (slice 2b). None on any TMDB /
    /// network error — the caller treats the show as unknown rather than failing
    /// the whole /following response.
    pub async fn tv_status(&self, tmdb_id: u64) -> Option<TvStatus> {
        self.tv_status_sources(tmdb_id, SourceCheckMode::Home, (0, 0), &[])
            .await
    }

    pub async fn tv_status_sources(
        &self,
        tmdb_id: u64,
        mode: SourceCheckMode,
        watched: (u32, u32),
        seen_seasons: &[u32],
    ) -> Option<TvStatus> {
        if self.tmdb_key.is_empty() {
            return None;
        }
        let url = format!(
            "https://api.themoviedb.org/3/tv/{tmdb_id}?api_key={}&append_to_response=external_ids",
            self.tmdb_key
        );
        let cached = self
            .tv_details
            .lock()
            .unwrap()
            .get(&tmdb_id)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(300))
            .map(|(_, d)| d.clone());
        let d = if let Some(d) = cached {
            d
        } else {
            let resp = self
                .client
                .get(&url)
                .timeout(Duration::from_secs(8))
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?;
            let d: Value = resp.json().await.ok()?;
            d.get("id")?;
            self.tv_details
                .lock()
                .unwrap()
                .insert(tmdb_id, (Instant::now(), d.clone()));
            d
        };
        let ep = |v: &serde_json::Value| -> Option<(u32, u32, String, String)> {
            let o = v.as_object()?;
            Some((
                o.get("season_number")?.as_u64()? as u32,
                o.get("episode_number")?.as_u64()? as u32,
                o.get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                o.get("air_date")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
            ))
        };
        let seasons = d["seasons"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        let sn = s.get("season_number")?.as_u64()? as u32;
                        let ec = s.get("episode_count")?.as_u64()? as u32;
                        (sn > 0).then_some((sn, ec)) // exclude specials (season 0)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut source_wait = None;
        let mut last_aired = ep(&d["last_episode_to_air"]);
        let mut next_episode = ep(&d["next_episode_to_air"]);
        // TVmaze correction (accurate dates + a just-aired episode TMDB lags on) —
        // powers the /home "Coming soon" + New-Episodes tracker with the REAL
        // platform date. None → keep TMDB. Only overrides when TVmaze has a value.
        let name = d["name"].as_str().unwrap_or("");
        let imdb = d["external_ids"]["imdb_id"].as_str();
        if let Some(eps) = self.tvmaze_episodes(name, imdb).await {
            let today = sthlm_today();
            let show: ShowInfo = serde_json::from_value(json!({
                "tmdb_id": tmdb_id, "title": name, "imdb_id": imdb,
                "original_language": d["original_language"],
                "spoken_languages": tmdb_spoken_languages(&d)
            }))
            .ok()?;
            let mut available = HashMap::new();
            if let Some(imdb) = imdb {
                for e in &eps {
                    let age = e.date.as_deref().and_then(|date| release_age(date, &today));
                    if (e.season, e.episode) <= watched || seen_seasons.contains(&e.season) {
                        continue;
                    }
                    // Recent releases only; never crawl the backlog on every Home load.
                    // Retain already tracked missing releases for on-demand rechecks.
                    let tracked = self
                        .episode_sources
                        .lock()
                        .unwrap()
                        .contains_key(&format!("{imdb}:{}:{}", e.season, e.episode));
                    if !age.is_some_and(|age| (0..=2).contains(&age) || (age > 2 && tracked)) {
                        continue;
                    }
                    if matches!(mode, SourceCheckMode::Background)
                        && source_check_interval(mode, age.unwrap()).is_none()
                    {
                        continue;
                    }
                    let result = self
                        .episode_sources(imdb, &show, e.season, e.episode, mode, age.unwrap())
                        .await;
                    let status = match result {
                        Ok(results) => {
                            if results.iter().any(|r| !r.plays_only_by_hand()) {
                                "available"
                            } else {
                                "awaiting_sources"
                            }
                        }
                        Err(_) => "check_failed",
                    };
                    available.insert((e.season, e.episode), status);
                }
            }
            let (last, next) =
                tvmaze_pick_with_sources(&eps, &today, chrono::Utc::now().timestamp(), &available);
            if let Some(next) = &next {
                source_wait = available
                    .get(&(next.season, next.episode))
                    .filter(|s| **s != "available")
                    .map(|s| s.to_string());
            }
            let to_tuple = |r: EpisodeRef| {
                (
                    r.season,
                    r.episode,
                    r.name.unwrap_or_default(),
                    r.air_date.unwrap_or_default(),
                )
            };
            if eps.iter().any(|ep| ep.date.is_some()) {
                last_aired = last.map(&to_tuple);
                next_episode = next.map(&to_tuple);
            }
        }
        Some(TvStatus {
            name: d["name"].as_str().unwrap_or("").to_string(),
            poster_url: tmdb_poster_url(d["poster_path"].as_str()),
            backdrop_url: tmdb_backdrop_url(d["backdrop_path"].as_str()),
            status: d["status"].as_str().unwrap_or("").to_string(),
            last_aired,
            next_episode,
            seasons,
            source_wait,
        })
    }

    /// Accurate episode air dates for a series from TVmaze (free, no key), which
    /// corrects TMDB's date-only `air_date` lag (Silo S03E06: TMDB=Aug 6, real
    /// Apple TV+=Aug 7) AND surfaces a just-aired episode TMDB hasn't caught up to
    /// yet (Star Trek S04E03 out while TMDB still said latest=E02). Returns the full
    /// episode list (dates in Europe/Stockholm), or None when TVmaze has no VERIFIED
    /// match — the caller then keeps TMDB's dates. 6h in-memory cache (per imdb/title).
    ///
    /// Robust show-id join: `/singlesearch/shows?q=<title>` (name match) THEN
    /// cross-check `externals.imdb == our imdb_id`. TVmaze's `/lookup/shows?imdb=`/
    /// `?thetvdb=` are UNRELIABLE (returned null for Silo despite the crosslink),
    /// so name-search + imdb equality is the dependable path.
    async fn tvmaze_episodes(&self, title: &str, imdb_id: Option<&str>) -> Option<Vec<TvEp>> {
        let key = imdb_id
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| title.to_ascii_lowercase());
        if let Some((at, v)) = self.tvmaze_cache.lock().unwrap().get(&key) {
            if at.elapsed() < Duration::from_secs(6 * 3600) {
                return v.clone();
            }
        }
        let fetched = self.tvmaze_fetch(title, imdb_id).await;
        self.tvmaze_cache
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), fetched.clone()));
        fetched
    }

    /// TVmaze's own verdict on whether a show is still running.
    ///
    /// Complementary to TMDB rather than redundant: TMDB distinguishes `Canceled` from
    /// `Ended`, TVmaze carries `To Be Determined` for a show that has aired a season and
    /// has no renewal decision yet — which is the state a viewer most wants named and
    /// the one TMDB has no word for. Cached 6h; a status does not move hour to hour.
    async fn tvmaze_show_status(&self, title: &str, imdb_id: Option<&str>) -> Option<String> {
        let key = imdb_id
            .filter(|s| !s.is_empty())
            .map(|s| format!("st:{s}"))
            .unwrap_or_else(|| format!("st:title:{}", title.to_lowercase()));
        if let Some((at, v)) = self.tvmaze_status_cache.lock().unwrap().get(&key) {
            if at.elapsed() < Duration::from_secs(6 * 3600) {
                return v.clone();
            }
        }
        let out = self.tvmaze_status_fetch(title, imdb_id).await;
        self.tvmaze_status_cache
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), out.clone()));
        out
    }

    async fn tvmaze_status_fetch(&self, title: &str, imdb_id: Option<&str>) -> Option<String> {
        let show: Value = self
            .client
            .get("https://api.tvmaze.com/singlesearch/shows")
            .query(&[("q", title)])
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        // Same imdb cross-check the episode path uses: a name search can land on the
        // wrong show, and a wrong show's status is worse than none.
        if let Some(want) = imdb_id.filter(|s| !s.is_empty()) {
            let got = show["externals"]["imdb"].as_str().unwrap_or("");
            if !got.eq_ignore_ascii_case(want) {
                return None;
            }
        }
        show.get("status")
            .and_then(|v| v.as_str())
            .map(String::from)
    }

    /// Name + air date for ONE episode, TVmaze-corrected.
    ///
    /// `episode_detail` goes straight to TMDB, whose date-only `air_date` lags the real
    /// platform drop by about a day — the reason TVmaze correction exists at all. Using
    /// it raw made `/home` and `/search` disagree by one day about the SAME episode
    /// (Silo S03E09 "Farewell": /home said Aug 27, search said Aug 28), so before
    /// midnight the landing page offered an episode that the search it opened then
    /// refused as unaired. Two sources for one fact is the bug; this is the one door.
    pub async fn episode_air(
        &self,
        tmdb_id: u64,
        imdb_id: Option<&str>,
        title: &str,
        season: u32,
        episode: u32,
    ) -> (String, String) {
        if let Some(eps) = self.tvmaze_episodes(title, imdb_id).await {
            if let Some((name, date)) = tvmaze_date_for(&eps, season, episode) {
                // Keep TMDB's name if TVmaze has none, but the DATE is TVmaze's job.
                if let Some(d) = date {
                    let tmdb = self.episode_detail(tmdb_id, season, episode).await;
                    let nm = name.unwrap_or_else(|| tmdb.map(|(n, _, _)| n).unwrap_or_default());
                    return (nm, d);
                }
            }
        }
        self.episode_detail(tmdb_id, season, episode)
            .await
            .map(|(name, date, _)| (name, date))
            .unwrap_or_default()
    }

    async fn tvmaze_fetch(&self, title: &str, imdb_id: Option<&str>) -> Option<Vec<TvEp>> {
        // 1. Resolve the show by name; verify it's the right one via imdb.
        let show: Value = self
            .client
            .get("https://api.tvmaze.com/singlesearch/shows")
            .query(&[("q", title)])
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let id = show.get("id")?.as_u64()?;
        if let Some(want) = imdb_id.filter(|s| !s.is_empty()) {
            let got = show["externals"]["imdb"].as_str().unwrap_or("");
            if !got.eq_ignore_ascii_case(want) {
                return None; // wrong show — do NOT feed a mismatched schedule; keep TMDB
            }
        }
        // 2. Full episode list with tz-aware airstamps.
        let eps: Value = self
            .client
            .get(format!("https://api.tvmaze.com/shows/{id}/episodes"))
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let out: Vec<TvEp> = eps
            .as_array()?
            .iter()
            .filter_map(|e| {
                let season = e.get("season")?.as_u64()? as u32;
                let episode = e.get("number")?.as_u64()? as u32;
                if season == 0 {
                    return None; // specials
                }
                let name = e
                    .get("name")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                Some(TvEp {
                    season,
                    episode,
                    name,
                    date: tvmaze_local_date(e),
                    airstamp: e["airstamp"].as_str().map(String::from),
                    explicit_airtime: e["airtime"].as_str().is_some_and(|s| !s.is_empty()),
                })
            })
            .collect();
        (!out.is_empty()).then_some(out)
    }

    /// A single episode's (name, air_date) via TMDB — used for the followed-shows
    /// tracker to show the NEXT-UNWATCHED episode's title + air date (which isn't
    /// in the show payload when it's earlier than `last_episode_to_air`). None on
    /// any error, and ("", "") fields tolerated (episode name/date can be blank).
    /// RAW TMDB episode lookup — PRIVATE ON PURPOSE.
    ///
    /// TMDB's date-only `air_date` lags the real platform drop by about a day, so this
    /// is not a safe source for "has it aired?". `/home` called it directly and ended up
    /// a day out of step with `/search` on the same episode, offering an episode the
    /// search then refused as unaired. Callers outside this module use `episode_air`,
    /// which applies the TVmaze correction; privacy is what keeps that the ONLY door,
    /// since a comment would not have stopped the call that caused this.
    async fn episode_detail(
        &self,
        tmdb_id: u64,
        season: u32,
        episode: u32,
    ) -> Option<(String, String, Option<u32>)> {
        if self.tmdb_key.is_empty() {
            return None;
        }
        let url = format!(
            "https://api.themoviedb.org/3/tv/{tmdb_id}/season/{season}/episode/{episode}?api_key={}",
            self.tmdb_key
        );
        let resp = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .ok()?;
        let d: serde_json::Value = resp.json().await.ok()?;
        d.get("id")?;
        Some((
            d["name"].as_str().unwrap_or("").to_string(),
            d["air_date"].as_str().unwrap_or("").to_string(),
            plausible_runtime_min(d["runtime"].as_u64()),
        ))
    }
}

/// A runtime in minutes, kept only when it could be a real one. TMDB reports 0
/// for "unknown", and a wrong runtime turns every size into a wrong bitrate, so
/// an implausible value is treated as absent rather than believed.
fn plausible_runtime_min(minutes: Option<u64>) -> Option<u32> {
    minutes.filter(|m| (5..=600).contains(m)).map(|m| m as u32)
}

/// Detect HEVC/x265 from torrent filename — these need NVENC re-encoding
/// for Chromecast.
///
/// Apr 15, 2026 fix: some release groups (e.g. `playWEB`) format the codec
/// as `H 265` with a literal space instead of `h265` / `h.265`. The Apr 15
/// S05E02 incident: `The Boys S05E02 Teenage Kix 2160p AMZN WEB-DL DDP5 1
/// Atmos H 265-playWEB.mkv` was ranked as result 1 above a 1080p H.264
/// release because `is_hevc_from_title` didn't match "h 265" and treated it
/// as H.264. Ruby then played the 4K HEVC → NVENC couldn't real-time
/// transcode → bad. We now normalize runs of whitespace/dots between the
/// codec family letter and the version number before checking.
/// Canonical torrent-result ranker, shared between production and tests.
/// Sorts `results` in place using the 5-tier order, then assigns 1-based ids.
///
/// **Apr 15 v3.1.0 policy rework**: 1080p is the sweet spot for the TVs it was built for (TVs
/// max at 1080p native; 4K is wasted) AND HEVC→H.264 transcode at 1080p is
/// fast enough on the server's GTX 1650 (~6x realtime) to absorb the latency
/// cost. The old v3.0.0 policy put H.264 insta-play above resolution
/// (tier 2 dominated tier 4); the new policy inverts this because a 1080p
/// HEVC transcode is preferable to a 720p H.264 insta-play on a 1080p TV.
/// 2160p is demoted BELOW 480p because (a) no display benefit, (b) 4K
/// NVENC transcode is ~3x heavier than 1080p, (c) it's a bandwidth sink.
///
/// **Tiers (first disagreement wins)**:
/// 1. **Single-file > season pack.** `webtorrent -s` is unreliable for
///    multi-file torrents — most single-file torrents cast fastest and
///    most reliably on Chromecast.
/// 2. **Non-Dolby-Vision > Dolby Vision.** HARD GPU gate, not a
///    preference: NVENC on GTX 1650 cannot decode DV profile 5/7 RPU
///    NAL units cleanly. It logs "RPU validation failed" every frame and
///    transcodes at 0.937x realtime — unviable for live streaming. DV
///    is demoted before anything else so a non-viable DV release can
///    never win a lower tier. Promoted from v3.0.0 tier 3 because it's
///    a hardware limit, not a quality judgment.
/// 3. **Target resolution preference**: `1080p > 720p > 480p > 2160p >
///    unknown`, only when the higher-preference option has ≥50 seeds.
///    1080p is the native resolution of every TV in the house (Apr 2026);
///    720p and 480p are reasonable fallbacks if 1080p isn't viable;
///    2160p is dead-last because its pixels are discarded by the TV
///    scaler AND the extra transcode cost is meaningful on a GTX 1650.
///    Raised above codec preference in v3.1.0 because HEVC 1080p → H.264
///    1080p transcode is fast enough that the quality win beats the
///    insta-play loss vs 720p H.264.
/// 4. **H.264 > HEVC within same resolution.** Insta-play tiebreak when
///    two releases are at the same target resolution + same DV status.
///    Demoted from v3.0.0 top-level tier 2 because HEVC transcode at
///    1080p is acceptable; still matters within the same resolution
///    bucket because 1080p H.264 is strictly faster to play than 1080p
///    HEVC (no transcode).
/// 5. **More seeds > fewer seeds** — final tiebreak within the same
///    resolution + codec bucket.
/// May 13, 2026 v3.4.1 — composite resolution-with-viability tier value.
///
/// v3.4.0's tier 3 used an asymmetric seed-viability gate (≥50 seeds on the
/// HIGHER-resolution operand to fire). That produced a non-transitive
/// comparator — the May 13 PM Night Manager S02E05 fixture exposed a 3-way
/// cycle (1080p HEVC 65 > 720p H.264 51 via tier 3; 1080p H.264 17 > 1080p
/// HEVC 65 via tier 4; 720p H.264 51 > 1080p H.264 17 via tier 5 because
/// tier 3 fell through on insufficient seeds). Rust's `sort_by` requires a
/// total order; non-transitive input produces undefined output.
///
/// v3.4.1 fix: bake viability into the resolution-tier value itself, so tier 3
/// always provides a STRICT total order on `effective_res_tier`. An unviable
/// 1080p (e.g. 17 seeds) demotes to bucket 3 — below any viable 720p (bucket
/// 1) and any viable 480p (bucket 2). Tier 4 then only fires within the same
/// effective bucket (i.e. both viable 1080p, both viable 720p, etc.) where
/// the H.264-over-HEVC tiebreak is well-defined.
///
/// **Bucket mapping** (lower = ranked higher):
///   0 → 1080p with ≥50 seeds (target, fully viable)
///   1 →  720p with ≥50 seeds
///   2 →  480p with ≥50 seeds
///   3 → 1080p with <50 seeds (unviable, demoted below all viable lower tiers)
///   4 →  720p with <50 seeds
///   5 →  480p with <50 seeds
///   6 → 2160p / 4K / UHD (any seed count — house policy demotes 4K)
///   7 → unknown / unclassified resolution
///
/// **Generic lesson** (consider when designing other multi-criteria
/// comparators): pairwise threshold-fallthrough rules ("if operand X >
/// threshold do this, else fall to next tier") are a classic source of
/// non-transitive comparators. Bake all per-operand attributes into a SINGLE
/// per-operand value, then compare values directly — total order is then
/// structurally guaranteed.
/// 2026-09-05: the resolution policy is TARGET-SCOPED, exactly as the codec
/// preference has been since v3.19, and along the same axis — does this target
/// re-encode through the server's NVENC, or decode natively?
///
/// `transcoding` TRUE (chromecast, renderer): the historical mapping.
/// Those screens are 1080p, and 4K NVENC transcode is about 3x the work for
/// pixels the panel cannot show, so 2160p stays demoted below everything.
///
/// `transcoding` FALSE (vlc, phone/browser): the Mac monitor is 4K and decodes
/// HEVC natively, so 2160p is the NATIVE resolution and ranks FIRST. This
/// reverses the demotion for that target only. The reason is optical rather
/// than a preference: a 1080p source shown on a 4K panel is upscaled 2x, and at
/// close viewing distance it reads as soft no matter how high its bitrate goes.
/// Anchor (2026-09-05): a 2.33 GB 1080p WEB-DL at roughly 5.2 Mbps — already
/// 2.5x the bitrate of what the ranker had been picking — was still visibly
/// compressed at close distance on the 4K monitor.
///
/// The value is a per-result BUCKET rather than a pairwise comparison, which is
/// what keeps this a strict total order (see the history note above).
///
/// It no longer encodes anything about the swarm. Until 2026-09-06 a seed-viability
/// bar was baked in here, so a thin-swarm 2160p dropped below every better-seeded
/// lower resolution; that was a prediction about delivery, and spela measures
/// delivery instead (racing, the stall gate, source rotation). The only thing that
/// can still push a 4K down is `is_starved_4k`, which is a judgement about PICTURE.
#[cfg_attr(not(test), allow(dead_code))] // test entry point; production calls the _forced form
pub(crate) fn effective_res_tier(
    r: &TorrentResult,
    transcoding: bool,
    best_1080p_bpp: Option<f64>,
) -> u32 {
    effective_res_tier_forced(r, transcoding, best_1080p_bpp, false)
}

pub(crate) fn effective_res_tier_forced(
    r: &TorrentResult,
    transcoding: bool,
    best_1080p_bpp: Option<f64>,
    force_4k: bool,
) -> u32 {
    effective_res_tier_full(r, transcoding, transcoding, best_1080p_bpp, force_4k)
}

/// Resolution tier with the two decisions the `transcoding` flag used to conflate
/// pulled apart (2026-09-06).
///
/// `hd_first` picks the ORDERING — 2160p last, for a 1080p panel or a capped
/// preference. `strict_seeds` picks the VIABILITY BAR — 50 for the Chromecast
/// path, where a slow start is the cost, against 20 for native decode.
///
/// They were one flag, so asking to cap at 1080p silently imported the Chromecast
/// seed bar as well: on The Diplomat S03E07 that excluded a 46-seed 1.95 GB and a
/// 21-seed 479 MB release, leaving one candidate, and both capped modes returned
/// the same file whether the viewer had asked for the fattest 1080p or the
/// smallest. Caught by the tests for those two modes disagreeing with each other.
pub(crate) fn effective_res_tier_full(
    r: &TorrentResult,
    hd_first: bool,
    _strict_seeds: bool,
    best_1080p_bpp: Option<f64>,
    force_4k: bool,
) -> u32 {
    let transcoding = hd_first;
    // Retained but never set true in production since 2026-09-05: the force-4K
    // override it served was replaced by frugal mode (see `RankOpts::frugal`)
    // once the pack-penalty removal made a good 4K rank first on its own. Kept
    // because the shape is right if a force-a-resolution override is ever wanted
    // again, and because deleting it would take the reasoning with it.
    // An explicit ask for 4K skips the remaining guard, the bits-per-pixel floor.
    // (It skipped the seed-viability bar too, until that bar was removed outright
    // on 2026-09-06.) The floor exists to stop the ranker CHOOSING a doubtful 4K on
    // its own; when the viewer chooses it, the question it answers has already
    // been answered. Anchor 2026-09-06: a 15-seed 10.6 Mbps 2160p of The Diplomat
    // S03E07 was under both, correctly by their own logic, and was still the thing
    // he wanted.
    if force_4k && resolution_tier(&r.title) == 3 {
        return 0;
    }
    let base = resolution_tier(&r.title);
    // NO SEED-VIABILITY BAR since 2026-09-06. It used to demote any resolution
    // whose swarm looked thin, below every viable lower one — an EXCLUSION dressed
    // as an ordering.
    //
    // It was a PREDICTION about delivery in a system that MEASURES delivery.
    // Racing already fires whenever the pick is under `race_seed_threshold` and
    // tries the alternatives for real; the stall gate condemns a source that sends
    // nothing; the remote rotates past up to three dead ones. Seed count is a
    // tracker-scrape CLAIM, not deliverable capacity — this project has a measured
    // case of a "344-seed" release connecting three real peers at 0 B/s — so the
    // bar was excluding real candidates on a number that does not mean what it
    // says, to answer a question the machinery downstream answers empirically.
    // That is `Observe, don't predict` almost verbatim: when a cheap oracle exists,
    // search and evaluate rather than filter on a heuristic.
    //
    // Cost of being wrong is now bounded and VISIBLE: a dead pick costs the stall
    // gate plus a rotation, and the waiting bar's stripes stop moving while it
    // happens. Cost of the bar was invisible and permanent — it silently withheld
    // 4K that would have played (The Diplomat S03E07: a 5-seed 19 Mbps and a
    // 15-seed 10.6 Mbps 2160p both excluded on Auto).
    //
    // Seeds still PREFER, they no longer EXCLUDE: they remain the final tiebreak,
    // so between otherwise-equal sources the better-seeded one still wins.
    //
    // The bits-per-pixel floor STAYS. It is a different kind of thing: a judgement
    // about picture quality, which no downstream measurement replaces, and it is
    // what stops a thin 3 GB "4K" beating a fat 5 GB 1080p. Reachable deliberately
    // through the 4K preference.
    if transcoding {
        match base {
            0 => 0, // 1080p — the target for a 1080p panel
            1 => 1, // 720p
            2 => 2, // 480p
            3 => 3, // 2160p — demoted: the panel cannot show it and NVENC pays 3x
            _ => 4, // unknown / unclassified
        }
    } else {
        // A 4K is only 4K if its bitrate backs the pixels.
        let starved = is_starved_4k(r, best_1080p_bpp);
        match (base, starved) {
            (3, false) => 0, // 2160p, and the bitrate backs it
            (0, _) => 1,     // 1080p
            (3, true) => 2,  // 2160p but STARVED → below a good 1080p
            (1, _) => 3,     // 720p
            (2, _) => 4,     // 480p
            _ => 5,          // unknown / unclassified
        }
    }
}

/// Torrentio's `streams` array as spela's own result type, unranked and
/// unfiltered. A free function rather than a closure inside `torrentio_streams`
/// so a test can push a REAL recorded payload through the same parser the live
/// search uses — the ranker crash of 2026-10-03 was only reproducible with real
/// seed counts and sizes, which no hand-written grid had.
fn torrent_results_from_streams(resp: &Value) -> Vec<TorrentResult> {
    resp["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|s| {
            let title_text = s["title"].as_str().unwrap_or("");
            let meta = parse_torrentio_title(title_text);
            let quality = s["name"]
                .as_str()
                .unwrap_or("")
                .replace("Torrentio\n", "")
                .trim()
                .to_string();
            let info_hash = s["infoHash"].as_str().unwrap_or("").to_string();
            let (torrent_title, languages) = parse_torrentio_languages(title_text);
            let filename = s["behaviorHints"]["filename"]
                .as_str()
                .or_else(|| title_text.split('\n').next())
                .unwrap_or("Unknown")
                .to_string();

            TorrentResult {
                id: 0, // assigned after sorting
                quality,
                title: filename,
                seeds: meta.0,
                size: meta.1,
                source: meta.2,
                magnet: build_magnet(
                    &info_hash,
                    s["behaviorHints"]["filename"].as_str().unwrap_or(""),
                ),
                info_hash,
                file_index: s["fileIdx"].as_u64().map(|n| n as u32),
                partial_pct: None, // enriched by the /search handler (media_dir scan)
                cam: false,        // written by the ranker
                other_year: None,  // written by `torrentio_streams` for a film
                torrent_title,
                languages,
                dub: None, // written by the ranker
                dolby_vision_p5: false,
            }
        })
        .collect()
}

/// How many ranked results a search hands to a client.
pub const MAX_RESULTS: usize = 40;

/// Bound a ranked list to what a client is shown. Call it AFTER the last
/// ranking for the request: the cut keeps whatever that ranking put first, so
/// a cut made under one target's order silently decides what another target
/// can ever be offered.
pub fn truncate_ranked(results: &mut Vec<TorrentResult>) {
    results.truncate(MAX_RESULTS);
}

/// Put the releases too heavy for the viewer's link after all the others, each
/// half keeping the order the ranking gave it. A release of unknown size stays
/// where it is.
pub fn demote_heavier_than(results: &mut [TorrentResult], max_mbps: f64, runtime_min: u32) {
    let max_bytes = max_mbps * 1e6 / 8.0 * f64::from(runtime_min) * 60.0;
    results.sort_by_key(|r| {
        crate::server::parse_size_to_bytes(&r.size).is_some_and(|b| b as f64 > max_bytes)
    });
    for (i, r) in results.iter_mut().enumerate() {
        r.id = i + 1;
    }
}

#[cfg_attr(not(test), allow(dead_code))] // test entry point; production ranks via rank_results_mut_prefer
pub fn rank_results_mut(results: &mut [TorrentResult]) {
    // Default preserves the historical behaviour (Chromecast/NVENC needs H.264).
    // CLI + Ruby default to the Chromecast target, so this is the right default.
    // `None` language → `language_fit_bucket` falls back to English.
    rank_results_mut_prefer(results, true, None);
}

/// `prefer_h264`: when true (Chromecast — NVENC can't cheaply decode HEVC, so an
/// H.264 release insta-plays), tier 4 prefers H.264 over HEVC (with the 30× seed-
/// disparity override). When false (VLC / browser / phone — native HEVC decode,
/// no transcode), tier 4 is SKIPPED, so HEVC and H.264 rank purely by seeds — a
/// well-seeded HEVC (e.g. 253-seed x265) beats a starved H.264 (18-seed). The
/// original H.264 preference (v3.0.0) predates non-Chromecast targets; scoping it
/// to Chromecast is the correct refinement now that VLC/browser handle HEVC.
/// What the viewer asked the ranker for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum QualityPref {
    /// The ranker's own judgement, guards and all.
    #[default]
    Auto,
    /// Give me 4K if any exists, whatever the guards think. It skips the
    /// bits-per-pixel starvation test, so it reaches even a 4K whose bitrate says
    /// it will look worse than the 1080p beside it, and it skips the size ceiling
    /// (2026-10-04), so among the 4Ks the FATTEST leads. Language and seeds still
    /// sort the rest. This is the deliberate way to a disc remux.
    ForceUhd,
    /// Cap at 1080p, but otherwise rank as Auto does. With a known runtime that
    /// is the best-seeded 1080p that is good enough (2026-10-04); without one it
    /// is the fattest 1080p, as before. Never the smallest, which is Saver. For a
    /// screen that cannot use the pixels on a connection that can afford the bytes.
    CapHd,
    /// Bandwidth costs money: cap at 1080p AND take the SMALLEST encode. Roughly
    /// 12 GB to 1 GB for the same episode.
    Saver,
}

impl QualityPref {
    /// Parse the wire form. Anything unrecognised is Auto, so a stale client or a
    /// hand-typed URL degrades to the ranker's judgement rather than to an error.
    pub fn from_param(s: Option<&str>) -> Self {
        match s.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "uhd" | "4k" | "2160" => Self::ForceUhd,
            "hd" | "1080" => Self::CapHd,
            "saver" | "frugal" | "1" => Self::Saver,
            _ => Self::Auto,
        }
    }
    /// The word the web page uses for this preference.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ForceUhd => "uhd",
            Self::CapHd => "hd",
            Self::Saver => "saver",
        }
    }
    pub fn is_saver(self) -> bool {
        self == Self::Saver
    }
    /// Both capped modes hand the resolution tier the transcoding mapping, which
    /// already sorts 2160p last — the same ordering for a different reason.
    pub fn caps_to_hd(self) -> bool {
        matches!(self, Self::CapHd | Self::Saver)
    }
}

/// What the ranker is ranking FOR. Introduced 2026-09-05 when a third knob
/// arrived: three positional arguments, two of them bare bools, is the shape
/// where a caller silently swaps them and nothing complains.
#[derive(Clone, Copy)]
pub struct RankOpts<'a> {
    /// This target re-encodes through the server's NVENC (chromecast, renderer), as
    /// opposed to decoding natively (vlc, phone). Drives the codec preference,
    /// the resolution policy and the Dolby Vision gate — all three turn on the
    /// same question.
    pub transcoding: bool,
    /// The show's TMDB `original_language`, for judging language fit.
    pub original_language: Option<&'a str>,
    /// What the viewer asked for, when they asked for anything.
    ///
    /// Auto is the ranker's own judgement and is right most of the time. The other
    /// two exist because it is judgement, not fact, and both directions of being
    /// wrong are ones only he can see: a 4K his guards declined (2026-09-06, a
    /// 15-seed 10.6 Mbps 2160p sat below a 6.6 Mbps 1080p — under the seed bar of
    /// the day AND under the bits-per-pixel floor, both correct in general and both
    /// wrong for someone who wants 4K and will wait), and the reverse when
    /// bandwidth is the scarce thing rather than pixels.
    ///
    /// The seed half of that has since been settled at the source: the bar was
    /// removed the same day, so Auto now reaches a thin-swarm 4K by itself and
    /// ForceUhd is left overriding the bits-per-pixel floor and, since 2026-10-04,
    /// the size ceiling.
    ///
    /// Replaces re-tuning thresholds every time a case comes out unwanted. A
    /// threshold moved to satisfy one episode is a threshold wrong for the next.
    pub pref: QualityPref,
    /// Runtime in minutes of the film or episode being ranked, when known. With
    /// it a size becomes a bitrate and the "good enough" ceiling applies (see
    /// `enough_mbps`). `None` ranks exactly as before the ceiling existed.
    pub runtime_min: Option<u32>,
}

pub fn rank_results_mut_prefer(
    results: &mut [TorrentResult],
    prefer_h264: bool,
    original_language: Option<&str>,
) {
    rank_results_mut_opts(
        results,
        RankOpts {
            transcoding: prefer_h264,
            original_language,
            pref: QualityPref::Auto,
            runtime_min: None,
        },
    );
}

/// The context a comparison is made in. The bits-per-pixel yardstick a 2160p
/// release is judged against is a property of the whole candidate SET, not of
/// any pair, so it is computed once and passed in; comparing two results in
/// isolation would measure them against a different yardstick than the real
/// sort uses, which is why this is a struct rather than four loose arguments.
struct RankCtx<'a> {
    prefer_h264: bool,
    original_language: Option<&'a str>,
    pref: QualityPref,
    best_1080p_bpp: Option<f64>,
    /// The best-seeded HEVC release in each bucket, for the transcoding target
    /// only: the yardstick an H.264 release's swarm is judged against by
    /// `codec_tier`. Empty for native targets, which have no codec preference.
    best_hevc_seeds: std::collections::HashMap<RankBucket, u32>,
    /// The runtime in seconds, present only when the "good enough" ceiling
    /// applies: the runtime is known AND the viewer left the judgement to the
    /// ranker (Auto, or capped at 1080p). The 4K preference asks for the fattest
    /// 4K and Saver for the smallest file, so neither has a ceiling.
    ceiling_secs: Option<f64>,
    /// The size in bytes of the smallest release that is ENOUGH, per group of
    /// releases the size tier chooses between (same bucket, same codec tier).
    /// The yardstick `LEAN_FACTOR` is applied to. Empty when no ceiling applies.
    smallest_enough: std::collections::HashMap<(RankBucket, u32), u64>,
    /// Similar-sized alternatives share their best size priority. Computed for
    /// the whole set, never pairwise (which would make the sort non-transitive).
    comparable_sizes: std::collections::HashMap<(RankBucket, u32, u64), u32>,
}

impl<'a> RankCtx<'a> {
    /// The one way a context is built, for the real sort and for tests alike, so
    /// a test cannot judge a pair against a yardstick the sort would not use.
    fn for_set(results: &[TorrentResult], opts: RankOpts<'a>) -> Self {
        let ceiling_secs = matches!(opts.pref, QualityPref::Auto | QualityPref::CapHd)
            .then_some(opts.runtime_min)
            .flatten()
            .map(|m| f64::from(m) * 60.0);
        let mut ctx = RankCtx {
            prefer_h264: opts.transcoding,
            original_language: opts.original_language,
            pref: opts.pref,
            best_1080p_bpp: best_1080p_bytes_per_pixel(results, ceiling_secs),
            best_hevc_seeds: std::collections::HashMap::new(),
            ceiling_secs,
            smallest_enough: std::collections::HashMap::new(),
            comparable_sizes: std::collections::HashMap::new(),
        };
        if ctx.prefer_h264 {
            let mut best = std::collections::HashMap::new();
            for r in results.iter().filter(|r| is_hevc_from_title(&r.title)) {
                let seeds = best.entry(rank_bucket(r, &ctx)).or_insert(0u32);
                *seeds = (*seeds).max(r.seeds);
            }
            ctx.best_hevc_seeds = best;
        }
        // After the HEVC yardstick, because the codec tier reads it.
        if let Some(secs) = ctx.ceiling_secs {
            let mut smallest = std::collections::HashMap::new();
            for r in results.iter().filter(|r| is_enough(r, secs)) {
                let Some(bytes) = crate::server::parse_size_to_bytes(&r.size) else {
                    continue;
                };
                let bucket = rank_bucket(r, &ctx);
                let group = (bucket, codec_key(r, bucket, &ctx));
                let least = smallest.entry(group).or_insert(bytes);
                *least = (*least).min(bytes);
            }
            ctx.smallest_enough = smallest;
        }
        if matches!(ctx.pref, QualityPref::Auto | QualityPref::CapHd) {
            let mut groups = std::collections::HashMap::<_, Vec<_>>::new();
            for r in results {
                let Some(bytes) = crate::server::parse_size_to_bytes(&r.size).filter(|b| *b > 0)
                else {
                    continue;
                };
                let bucket = rank_bucket(r, &ctx);
                let codec = codec_key(r, bucket, &ctx);
                groups
                    .entry((bucket, codec))
                    .or_default()
                    .push((bytes, base_size_key(r, &ctx)));
            }
            for ((bucket, codec), mut sizes) in groups {
                sizes.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                let mut start = 0;
                while start < sizes.len() {
                    // Largest-anchored groups: 10, 9.5 and 9 GB must not chain
                    // together merely because each neighbouring pair is close.
                    let largest = sizes[start].0;
                    let mut end = start + 1;
                    while end < sizes.len()
                        && u128::from(largest) * 100 <= u128::from(sizes[end].0) * 110
                    {
                        end += 1;
                    }
                    let priority = sizes[start..end].iter().map(|(_, key)| *key).min().unwrap();
                    for &(bytes, _) in &sizes[start..end] {
                        ctx.comparable_sizes
                            .insert((bucket, codec, bytes), priority);
                    }
                    start = end;
                }
            }
        }
        ctx
    }
}

/// Everything the ranker decides about one release, as a value that sorts.
///
/// 2026-10-03: the comparator used to be a chain of pairwise `if`s, and one of
/// them (the codec tier's seed-ratio override) compared the two operands'
/// seed counts against EACH OTHER. That is not transitive, and the real list
/// for Project Hail Mary held the cycle: a 1839-seed H.264 beat a 1227-seed
/// HEVC on codec, the HEVC beat a 15-seed H.264 on the 30x override, and the
/// 15-seed H.264 beat the 1839-seed one on size. Rust's sort detects that and
/// panics, so the search returned nothing at all.
///
/// The second time this class has bitten (see `effective_res_tier`), so it is
/// now ruled out by construction rather than by care: every tier is a FIELD,
/// the order is the derived lexicographic one, and a rule that needs to look
/// at the other operand cannot be written here. A tier that depends on the
/// rest of the list takes its yardstick from `RankCtx`, computed once.
///
/// Field order IS tier order. Lower sorts first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct RankKey {
    bucket: RankBucket,
    codec: u32,
    size: u32,
    dv_preference: bool,
    seeds: std::cmp::Reverse<u32>,
}

/// Tiers 0 to 3: the part of the key that decides which releases are
/// alternatives to one another. Separate from `RankKey` because the codec tier
/// judges an H.264 swarm against the best HEVC swarm in the SAME bucket.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
struct RankBucket {
    other_film: bool,
    unaddressable: bool,
    dv_gate: bool,
    cam: bool,
    dub: bool,
    res: u32,
    lang: u32,
}

/// The ranking comparator, extracted from the `sort_by` closure so a test can
/// assert directly that it is a STRICT TOTAL ORDER over a candidate set.
/// `sort_by` requires that and gives no diagnostic when it does not hold — a
/// non-transitive comparator surfaces as a ranking that changes with the input
/// ORDER, which reads like a scoring bug and is not one. This project has been
/// bitten by exactly that (see `effective_res_tier`), so the property is now
/// tested rather than argued.
#[cfg(test)] // the tests' view of the order; the real sort uses `rank_key` directly
fn rank_cmp(a: &TorrentResult, b: &TorrentResult, ctx: &RankCtx<'_>) -> std::cmp::Ordering {
    rank_key(a, ctx).cmp(&rank_key(b, ctx))
}

fn rank_bucket(r: &TorrentResult, ctx: &RankCtx<'_>) -> RankBucket {
    // Before everything (2026-10-04): the right film. A release that names a
    // different year is another film with the same title, and no property of it
    // matters after that. Marked when the list is fetched (`release_year_mismatch`).
    let other_film = r.other_year.is_some();

    // Tier 0: a release spela can ADDRESS beats one it cannot.
    //
    // Torrentio reports which file inside a torrent is the video (`fileIdx`).
    // When it cannot name one, `file_index` is None and `AddTorrentOptions`
    // gets `only_files: None`, which tells librqbit to fetch EVERY file. For a
    // single-file torrent that is harmless — all of it IS the film. For a
    // Blu-ray disc image it is the whole 35 GB of menus, extras and lossless
    // audio, and the feature is one file among dozens rather than the one being
    // prioritised, so the stream can sit at zero while gigabytes arrive.
    //
    // Anchor 2026-09-13, Terminator 3: `...1080p.CEE.BluRay.AVC.TrueHD.5.1-FGT`
    // is a BDMV folder, 35.47 GB with no fileIdx. It ranked FIRST because
    // `size_tier` reads size as bitrate — true when the size IS one file, and
    // wrong for a disc image, which wins the fattest-file test by not being a
    // file. Two hours in, 2.1 GB had landed: three complete menu/extra streams,
    // and ZERO bytes of the 31.11 GB feature.
    //
    // DEMOTED, never dropped. The same argument that removed the seed-viability
    // bar applies: an exclusion is invisible and permanent, and a title where
    // every release lacks a fileIdx would return an empty list. At the bottom it
    // is still reachable by hand, and the search card marks it.
    //
    // Rare in practice — measured across four live searches: 2 of 37 for this
    // title (the disc image and a Rifftrax multi-audio release), 0 of 16 and
    // 0 of 40 for the others. The 22.2 GB FraMeSToR REMUX carries `fileIdx: 0`
    // and is untouched, which is the case that proves this is not a size rule.
    let unaddressable = r.file_index.is_none();

    // Tier 1: non-DV > DV — a HARD gate, but ONLY for the transcoding target.
    //
    // The reason it exists is specific to one piece of hardware: the server's GTX
    // 1650 NVENC cannot parse a Dolby Vision profile 5/7 RPU, so a DV release
    // cast to a Chromecast produces no output at all. That is a genuine
    // capability wall and stays absolute.
    //
    // It is NOT a wall for the M2 decoding natively in VLC, and leaving it in
    // place there had a cost that only became visible once 4K was wanted:
    // essentially every 2160p WEB-DL of a streaming title ships with DV, so a
    // gate written about a GPU was quietly excluding the entire 4K catalogue
    // from a 4K monitor. For Star City S01E08 the single well-seeded 2160p was
    // a DV release sitting at position 37 of 39.
    //
    // So for native targets DV is demoted to a PREFERENCE (tier 6 below) rather
    // than a gate: a 4K DV release still beats a 1080p non-DV one, because
    // resolution is decided first, while between two otherwise-equal releases
    // the non-DV one still wins. Fredrik's own testimony is the evidence for
    // the lift — he has played DV before without noticing wrong colour — and
    // the failure mode if that is ever wrong is washed-out picture, visible in
    // the first second and revertible by moving this tier back up.
    //
    // 2026-11-07, that failure arrived, for one kind of DV only. VisionQuest
    // S01E02 (`...2160p DSNP WEB-DL DDP5 1 Atmos DV H 265-RAWR`) ffprobed as
    // profile 5 with `dv_bl_signal_compatibility_id=0`: no HDR10 or SDR picture
    // underneath, which VLC 3 cannot convert, so it played green. The DV that
    // played fine was the hybrid kind (`DV HDR`, profile 8), which carries an
    // HDR10 picture. The owner's ruling the same evening: demote profile 5 for VLC.
    // So for native targets the gate applies again, to profile 5 alone, as read
    // from the name (`dolby_vision_without_fallback`).
    // 2026-11-09: the name cannot tell profile 5 from 8 (VisionQuest S01E06 by
    // MeM.GP, named `DV.HDR` like its profile-8 siblings, was profile 5), so a mark
    // the BYTES set (`dolby_vision_p5`, from a probe of the served file) gates too.
    let dv_gate = (ctx.prefer_h264 && has_dolby_vision_in_title(&r.title))
        || r.dolby_vision_p5
        || dolby_vision_without_fallback(r);

    // Tier 2 (2026-10-04): a real source beats a cam copy. A release filmed in a
    // cinema or taken off a projector feed still says 1080p and still has a
    // size, so every tier below would rank it as picture. It sits AFTER the two
    // tiers above on purpose: those mark releases that cannot play properly at
    // all, and a cam at least plays. Demoted, never dropped, by the same argument
    // as tier 0: while a film is only in cinemas a cam is all there is.
    let cam = is_cam_source(&r.title);

    // Tier 2 (v3.4.1): composite `effective_res_tier` value that bakes
    // seed-viability into the resolution bucket. See `effective_res_tier`
    // doc for the full mapping + the non-transitive-comparator history
    // that motivated the redesign. Direct `cmp` on the bucket guarantees
    // total ordering; tier 4 only fires within the same bucket.
    // Frugal borrows the transcoding resolution mapping, which already sorts
    // 2160p last — the same ordering, for a different reason: there because
    // the panel cannot show the pixels, here because the pixels cost money.
    let res_transcoding = ctx.prefer_h264 || ctx.pref.caps_to_hd();
    let force = ctx.pref == QualityPref::ForceUhd;
    // Ordering follows the preference; the seed bar follows the TARGET. Capping
    // at 1080p on a native target must not also import the Chromecast bar.
    let res = effective_res_tier_full(
        r,
        res_transcoding,
        ctx.prefer_h264,
        ctx.best_1080p_bpp,
        force,
    );

    // Tier 5 (2026-09-05): language fit, WITHIN an equal resolution+viability
    // bucket. Star City S01E06 is the anchor — all three top candidates were
    // well-seeded 1080p, so they tied on every existing tier and seed count
    // alone decided: a Polish AI-dub (903) and a French MULTI (174) outranked
    // the plain English release (166), and it played with six French subtitle
    // tracks and no English one.
    //
    // Deliberately carries NO seed-viability term. The first draft baked
    // viability in and it was wrong twice over: it duplicated work the
    // resolution tier already did, and, because it ran first, it turned into a
    // seed filter BETWEEN two equally-clean releases, silently overriding the
    // codec tier's own tuned 30x seed-disparity rule (caught by
    // `test_ranking_h264_over_hevc_with_enough_seeds`). Language only ever
    // reorders releases that are already equal on resolution.
    let fit = language_fit(r, ctx.original_language);
    let lang = fit.bucket;

    // Tier 3 (2026-10-06): the original audio beats a dub, whatever the dub's
    // resolution or size. Fredrik's ruling the day a Russian release of Babylon
    // Berlin opened by itself: a dubbed copy is not played automatically "or
    // ranked high at all". Demoted and marked, never dropped: when nothing else
    // exists it is still there to tap. See `language_fit` for what counts.
    let dub = fit.dub.is_some();

    RankBucket {
        other_film,
        unaddressable,
        dv_gate,
        cam,
        dub,
        res,
        lang,
    }
}

/// The year of a film from TMDB's `release_date` (`YYYY-MM-DD`).
fn film_year(release_date: Option<&str>) -> Option<u16> {
    release_date?
        .get(..4)?
        .parse()
        .ok()
        .filter(|y| (1900..=2099).contains(y))
}

/// The year a release names, when it is NOT the year of the film searched for.
///
/// Films share titles: Street Fighter 1994 and 2026, Dune 1984 and 2021, The
/// Lion King 1994 and 2019. Torrentio sometimes lists one under the other's id,
/// and the title filter matches on the words of the title alone.
///
/// A release is the other film only when it names a year and NONE of the years
/// it names is within one of the film's (a festival year and a release year
/// differ by one often enough). Years that are part of the film's own TITLE do
/// not count: `Blade.Runner.2049.2017`, `Wonder.Woman.1984.2020`,
/// `2001.A.Space.Odyssey.1968`. No year in the name → no judgement.
///
/// Checked 2026-10-04 against Torrentio's lists for eight films, 436 releases,
/// four of them with a number in the title: nothing genuine was flagged.
fn release_year_mismatch(release_title: &str, film_title: &str, film_year: u16) -> Option<u16> {
    let title_tokens = release_tokens(film_title);
    let named: Vec<u16> = release_tokens(release_title)
        .iter()
        .filter(|t| t.len() == 4 && !title_tokens.contains(t))
        .filter_map(|t| t.parse::<u16>().ok())
        .filter(|y| (1900..=2099).contains(y))
        .collect();
    if named.iter().any(|y| y.abs_diff(film_year) <= 1) {
        return None;
    }
    named.first().copied()
}

/// Is this release a cam-class copy: filmed off a cinema screen, or pulled from
/// a projector or a film reel, rather than taken from a disc or a stream?
///
/// Read from the release NAME, and only from the part after the year or the
/// resolution, which is where scene names put the source. Both halves of that
/// are load-bearing:
///
/// - Torrentio's own `quality` label is NOT usable. It labels every release of
///   the 2018 film *Cam* as `CAM` (`Cam.2018.1080p.NF.WEB-DL.DD5.1.H264-CMRG`),
///   because its parser reads the title as a source tag. Checked live 2026-10-04.
/// - For the same reason a token BEFORE the year is the film's name, not a tag.
///
/// Tokens match exactly, never as substrings (`DTS` is not `TS`), and a trailing
/// container extension is dropped first: `.ts` is an MPEG transport stream.
/// A name with neither a year nor a resolution gets no judgement.
pub(crate) fn is_cam_source(title: &str) -> bool {
    let mut tokens = release_tokens(title);
    if tokens.last().is_some_and(|t| {
        matches!(
            t.as_str(),
            "MKV" | "MP4" | "AVI" | "TS" | "M2TS" | "M4V" | "MOV" | "WMV"
        )
    }) {
        tokens.pop();
    }
    let is_year = |t: &str| {
        t.len() == 4
            && (t.starts_with("19") || t.starts_with("20"))
            && t.bytes().all(|b| b.is_ascii_digit())
    };
    let is_res = |t: &str| {
        matches!(
            t,
            "480P" | "576P" | "720P" | "1080P" | "2160P" | "4K" | "UHD"
        )
    };
    let Some(anchor) = tokens.iter().position(|t| is_year(t) || is_res(t)) else {
        return false;
    };
    tokens[anchor + 1..].iter().any(|t| {
        matches!(
            t.as_str(),
            "CAM" | "CAMRIP" | "HDCAM" | "TS" | "HDTS" | "TELESYNC" | "TC" | "HDTC" | "TELECINE"
        )
    })
}

/// How many times the smallest sufficient copy a release may be and still count
/// as LEAN (2026-10-04, Fredrik: prefer the smaller of two good-enough copies;
/// if the smaller one turns out too slow, "one is bound to notice").
///
/// Among releases that are all enough, the lean ones rank first and seeds decide
/// among them; the rest follow, seeds deciding again. So a copy three times the
/// size of a sufficient one no longer leads for being the best-seeded, while
/// copies of comparable size are still chosen between by their swarms.
///
/// Relative to the smallest sufficient copy of the SAME group, not fixed bands:
/// a fixed band boundary splits two copies 10% apart and joins two that are 90%
/// apart, depending on where they happen to fall. The cost when the lean pick's
/// swarm is thin is bounded and visible, as for every thin pick: the stall gate,
/// the race against the next candidates (which the well-seeded fat copy joins)
/// and the fallback walk.
///
/// Raw bytes, not codec-weighted: what is being saved is the download.
const LEAN_FACTOR: f64 = 2.0;

/// The codec tier of one release in its bucket: `codec_tier` for the transcoding
/// target, nothing for native ones. Shared by the key and by the pre-pass that
/// finds the smallest sufficient copy per (bucket, codec) group.
fn codec_key(r: &TorrentResult, bucket: RankBucket, ctx: &RankCtx<'_>) -> u32 {
    if ctx.prefer_h264 {
        codec_tier(r, ctx.best_hevc_seeds.get(&bucket).copied())
    } else {
        0
    }
}

/// Codec preference for the TRANSCODING target, as a per-release value.
///
///   0 → H.264 with a usable swarm: plays without an NVENC transcode
///   1 → HEVC, or an H.264 too thin (<5 seeds) to be worth preferring
///   2 → H.264 whose swarm is dwarfed 30x by an HEVC alternative
///
/// `best_hevc_seeds` is the best-seeded HEVC release in the same bucket. Judging
/// each H.264 against that ONE number, instead of against whichever HEVC it
/// happens to be compared with, is what makes this a property of the release.
/// For any two releases it gives the same verdict the pairwise rule gave when
/// the HEVC in the pair IS the best-seeded one, which is the anchoring case.
fn codec_tier(r: &TorrentResult, best_hevc_seeds: Option<u32>) -> u32 {
    const MIN_SEEDS_FOR_CODEC_PREF: u32 = 5;
    // May 13, 2026 v3.4.0: when the HEVC alternative has ≥SEED_DISPARITY_OVERRIDE×
    // the seeds of the H.264 release, override the codec preference. See
    // `rank_key` tier 4 for the full rationale + Apr/May 2026 anchoring incident.
    const SEED_DISPARITY_OVERRIDE: u32 = 30;
    if is_hevc_from_title(&r.title) {
        return 1;
    }
    // `max(1)` guards seeds = 0 so the multiplier stays meaningful (without it,
    // saturating_mul yields 0 and any HEVC count satisfies the inequality).
    let dwarfed = best_hevc_seeds
        .is_some_and(|hevc| hevc >= r.seeds.max(1).saturating_mul(SEED_DISPARITY_OVERRIDE));
    if dwarfed {
        2
    } else if r.seeds >= MIN_SEEDS_FOR_CODEC_PREF {
        0
    } else {
        1
    }
}

/// Original size preference, before nearby sizes share a priority. Explicit
/// Saver and 4K keep this exact preference; Auto and 1080p balance close copies.
fn base_size_key(r: &TorrentResult, ctx: &RankCtx<'_>) -> u32 {
    let bucket = rank_bucket(r, ctx);
    let codec = codec_key(r, bucket, ctx);
    if ctx.pref.is_saver() {
        u32::MAX - size_tier(r) // smallest wins — the quota is the scarce thing
    } else if ctx.ceiling_secs.is_some_and(|secs| is_enough(r, secs)) {
        let lean = match (
            ctx.smallest_enough.get(&(bucket, codec)),
            crate::server::parse_size_to_bytes(&r.size),
        ) {
            (Some(&smallest), Some(bytes)) => bytes as f64 <= smallest as f64 * LEAN_FACTOR,
            _ => true,
        };
        if lean {
            0
        } else {
            1
        }
    } else {
        size_tier(r) + 2 // 0 and 1 are the two "enough" values, so they outrank any size
    }
}

fn rank_key(r: &TorrentResult, ctx: &RankCtx<'_>) -> RankKey {
    let bucket = rank_bucket(r, ctx);

    // Tier 4: H.264 > HEVC within same resolution + DV status (insta-play tiebreak).
    // May 13, 2026 v3.4.0 amendment — seed-disparity override:
    // when the HEVC alternative has ≥30× the seeds of the H.264 winner,
    // promote the HEVC. Rationale: well-seeded swarms (MeGusta-class,
    // 1000+ seeds) start streaming within seconds, while starved swarms
    // (Cinecalidad 99-seed Apr/May 2026 case) blocked librqbit's
    // first-piece fetch past ffmpeg's reconnect budget — 0 segments,
    // 75 s blue-cast icon, manual recovery. HEVC→H.264 NVENC transcode
    // on the server's GTX 1650 adds 5-10 s of cold-start cost, strictly
    // cheaper than waiting for a starved swarm or failing entirely. The
    // 30× threshold is "user-tuned conservative" — at 30× the H.264
    // winner is unambiguously inferior; below 30× the codec-cost
    // tradeoff isn't worth flipping. Per-resolution + DV gates still
    // fire first (tier 3 / tier 2), so this override only ever swaps
    // codec WITHIN the same resolution + DV bucket.
    //
    // AMENDED 2026-10-03: the override is measured against the BEST-seeded HEVC
    // in the bucket (see `codec_tier`), not against the other operand. The
    // pairwise form was not transitive and crashed the sort on a real list.
    //
    // Tier 4 fires ONLY for the Chromecast target (ctx.prefer_h264). Native-HEVC
    // targets (VLC / browser / phone) fall through to the later tiers, so a
    // well-seeded HEVC wins instead of being demoted below a starved H.264.
    let codec = codec_key(r, bucket, ctx);

    // Tier 5 (2026-09-05): bitrate, via file size. Everything above this has
    // tied — same resolution bucket, same viability, same language, same
    // codec — so these are genuinely alternative encodes of the same minutes,
    // and the bigger one is the less compressed one. This sits ABOVE seeds
    // deliberately: seed count was the de-facto quality decision and it
    // consistently picked the smallest file, because the tiny x265 rips are
    // the ones everybody seeds.
    //
    // AMENDED 2026-10-04: with a CEILING. Once a release carries enough bitrate
    // for its resolution (`is_enough`), more bytes earn nothing: every such
    // release shares the best value and the later tiers decide, which in
    // practice means seeds. Below the ceiling the order is the old one, bigger
    // first. See `enough_mbps` for the levels and the reasoning.
    //
    // AMENDED again the same day: among releases that are enough, the LEAN ones
    // come first — those no more than `LEAN_FACTOR` times the smallest sufficient
    // one in the same group. A tie on "enough" alone let seeds pick a 78 GB
    // remux over a 22 GB encode whenever the remux was the copy people kept
    // seeding (Blade Runner 2049: 211 seeds against 6). See `LEAN_FACTOR`.
    // A small size difference cannot outweigh a healthier swarm. The set-wide
    // bands also prevent an omitted codec tag from demoting an otherwise
    // comparable release below a named HEVC encode (2026-10-11).
    let size = crate::server::parse_size_to_bytes(&r.size)
        .and_then(|bytes| ctx.comparable_sizes.get(&(bucket, codec, bytes)).copied())
        .unwrap_or_else(|| base_size_key(r, ctx));

    // NO PACK PENALTY. It was tier 1 until 2026-09-05 — ahead of resolution,
    // language, codec and bitrate together — so a single episode taken from a
    // season pack lost to every standalone release however much better it was.
    // That is how the only well-seeded 2160p of Star City S01E08 (48 seeds,
    // 11.85 GB, about 24 Mbps) came to sit at position 16 behind a 1.00 GB
    // rip: it is `file_index: 7`, an episode inside a pack, as were all three
    // good 4Ks for that episode. The one that ranked HIGHER had a single seed.
    //
    // It was first moved below the quality tiers, then removed outright the
    // same evening, both on Fredrik's call. The reasoning: a pack costs
    // nothing extra to fetch. spela selects the single file (`only_files`),
    // Torrentio reports THAT file's size rather than the pack's, and the
    // pruner bounds the disk either way. The tier carried a one-line comment
    // and no recorded reason, so there was no intent to reconcile against.
    //
    // The one signal on the other side, recorded because it is the thing that
    // would bring this back: the Silence season pack is the source that died
    // nine seconds into playback on 2026-09-05. Being a pack was never shown
    // to be WHY — the vanish was `--play-and-exit`, and the stumble underneath
    // it was not diagnosed. If packs do turn out to stall more often, that is
    // the evidence to look for, and a penalty belongs below the quality tiers
    // rather than above them.

    // Tier 7 (2026-09-05): non-DV > DV for NATIVE targets, as a last preference
    // rather than the tier-2 gate. Everything else has tied, so this only ever
    // separates two releases that are otherwise the same pick — which is the
    // one place a mild uncertainty about VLC's Dolby Vision handling should be
    // allowed to decide anything.
    let dv_preference = !ctx.prefer_h264 && has_dolby_vision_in_title(&r.title);

    // Tier 8: more seeds > fewer seeds
    RankKey {
        bucket,
        codec,
        size,
        dv_preference,
        seeds: std::cmp::Reverse(r.seeds),
    }
}

pub fn rank_results_mut_opts(results: &mut [TorrentResult], opts: RankOpts<'_>) {
    // The marks first: the yardsticks below leave out every result that plays
    // only by hand, and a dub is known as one only once this has run.
    for r in results.iter_mut() {
        r.cam = is_cam_source(&r.title);
        r.dub = language_fit(r, opts.original_language).dub;
        // OR, never assignment: a mark already carried in (the bytes of a served
        // file said profile 5, `server::record_dolby_vision_p5`) outranks the name,
        // which cannot tell profile 5 from 8 (2026-11-09).
        r.dolby_vision_p5 = r.dolby_vision_p5 || dolby_vision_without_fallback(r);
    }
    // Pre-pass: the 1080p yardstick a 2160p release is judged against. Computed
    // once, outside the comparator, so every tier stays a per-result value.
    let ctx = RankCtx::for_set(results, opts);
    // A key, not a comparator: the order is the derived one on `RankKey`, so it
    // is total whatever the tiers say. Stable, like the `sort_by` it replaces.
    results.sort_by_cached_key(|r| rank_key(r, &ctx));

    // 2026-07-04: dead swarms are NOT dropped — the web remote marks them red
    // (mirrors the green "on disk" style) so the user SEES which sources are
    // slow/dead and can avoid them, rather than having them silently hidden.
    //
    // AMENDED 2026-09-06: they are no longer ordered low either. The seed bar
    // that used to demote them was removed, so seeds are the final TIEBREAK and
    // nothing more; a thin swarm can now lead the list, wearing its red marker,
    // and whether it delivers is settled by racing and the stall gate.
    for (i, r) in results.iter_mut().enumerate() {
        r.id = i + 1;
    }
}

/// Drop torrent results whose title doesn't contain all significant tokens
/// from the requested show's name. Apr 15, 2026 fix for the "French Chef
/// for The Boys S05E03" incident where Torrentio's IMDb-ID-routed endpoint
/// returned a completely different show's release as a top-seeded candidate.
/// Safety net: if filtering would drop ALL results, the unfiltered list is
/// returned instead (user gets SOMETHING to play, with a warning log).
///
/// Matching is token-based with stop-word filtering:
/// - Lowercased, split on non-alphanumerics.
/// - Common English articles / prepositions (`the`, `a`, `of`, etc.) are
///   dropped — "The Boys" has only `boys` as a significant token; "Game
///   of Thrones" has `game` and `thrones`.
/// - All significant tokens must appear somewhere in the result's title
///   string (substring match on the lowercased title).
///
/// Edge cases:
/// - Empty significant-token set (show title was all stop words): no
///   filter applied, returns the full list.
/// - Filter drops everything: returns the full list with a warning,
///   because "some spurious results" is less bad than "no results at all".
/// True if `air_date` (TMDB "YYYY-MM-DD") is strictly after today (Europe/Stockholm). Empty /
/// unparseable → false (fail open: treat as aired). Lexicographic comparison is
/// valid for zero-padded ISO dates.
fn is_future_date(air_date: &str) -> bool {
    if air_date.len() < 10 {
        return false;
    }
    air_date > sthlm_today().as_str()
}

/// Today's date in Fredrik's timezone (Europe/Stockholm) — the correct basis for
/// "has this episode aired?" against TVmaze/TMDB dates (a UTC "today" is up to a
/// day off near midnight).
fn sthlm_today() -> String {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Stockholm)
        .format("%Y-%m-%d")
        .to_string()
}

/// Use the announced date for global streaming (no explicit airtime). Only
/// convert an actual scheduled instant into the Stockholm calendar date.
fn tvmaze_local_date(e: &Value) -> Option<String> {
    if let Some(ts) = e
        .get("airstamp")
        .filter(|_| e["airtime"].as_str().is_some_and(|s| !s.is_empty()))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
            return Some(
                dt.with_timezone(&chrono_tz::Europe::Stockholm)
                    .format("%Y-%m-%d")
                    .to_string(),
            );
        }
    }
    e.get("airdate")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Only a populated airtime makes airstamp an explicit release instant.
/// Global streaming channels have synthetic airstamps, not announced release hours.
fn episode_is_future(ep: &TvEp, today: &str, now: i64) -> bool {
    if let Some(instant) = ep
        .airstamp
        .as_deref()
        .filter(|_| ep.explicit_airtime)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    {
        return instant.timestamp() > now;
    }
    ep.date.as_deref().is_some_and(|date| date > today)
}

/// Latest aired and next upcoming, evaluated on every call even for cached schedules.
fn tvmaze_pick(eps: &[TvEp], today: &str) -> (Option<EpisodeRef>, Option<EpisodeRef>) {
    tvmaze_pick_at(eps, today, chrono::Utc::now().timestamp())
}

fn tvmaze_pick_at(eps: &[TvEp], today: &str, now: i64) -> (Option<EpisodeRef>, Option<EpisodeRef>) {
    tvmaze_pick_with_sources(eps, today, now, &HashMap::new())
}

fn tvmaze_pick_with_sources(
    eps: &[TvEp],
    today: &str,
    now: i64,
    sources: &HashMap<(u32, u32), &str>,
) -> (Option<EpisodeRef>, Option<EpisodeRef>) {
    let pending = |e: &TvEp| {
        sources
            .get(&(e.season, e.episode))
            .map(|s| *s != "available")
            .unwrap_or_else(|| episode_is_future(e, today, now))
    };
    let to_ref = |e: &TvEp| EpisodeRef {
        season: e.season,
        episode: e.episode,
        name: e.name.clone(),
        air_date: e.date.clone(),
        unaired: Some(
            episode_is_future(e, today, now)
                && sources.get(&(e.season, e.episode)) != Some(&"available"),
        ),
    };
    let mut last: Option<&TvEp> = None;
    let mut next: Option<&TvEp> = None;
    for e in eps {
        if e.date.is_none() {
            continue;
        }
        if !pending(e) {
            if last.is_none_or(|l| (e.season, e.episode) > (l.season, l.episode)) {
                last = Some(e);
            }
        } else if next.is_none_or(|n| (e.season, e.episode) < (n.season, n.episode)) {
            next = Some(e);
        }
    }
    (last.map(&to_ref), next.map(&to_ref))
}

/// (name, date) for a specific episode in the TVmaze list — used to correct the
/// searched episode's air date (the unaired guard + the "Airs <date>" card line).
fn tvmaze_date_for(
    eps: &[TvEp],
    season: u32,
    episode: u32,
) -> Option<(Option<String>, Option<String>)> {
    eps.iter()
        .find(|e| e.season == season && e.episode == episode)
        .map(|e| (e.name.clone(), e.date.clone()))
}

fn filter_results_by_show_title(
    results: Vec<TorrentResult>,
    show_title: &str,
) -> Vec<TorrentResult> {
    let tokens = extract_significant_tokens(show_title);
    if tokens.is_empty() {
        return results;
    }
    let (matching, dropped): (Vec<_>, Vec<_>) = results.into_iter().partition(|r| {
        let lower = r.title.to_lowercase();
        tokens.iter().all(|t| lower.contains(t.as_str()))
    });
    if matching.is_empty() && !dropped.is_empty() {
        tracing::warn!(
            "Show-title filter dropped all {} Torrentio result(s) for tokens {:?} — returning unfiltered (user will see mixed results)",
            dropped.len(), tokens
        );
        return dropped;
    }
    if !dropped.is_empty() {
        tracing::info!(
            "Show-title filter dropped {} cross-show result(s) not matching {:?}",
            dropped.len(),
            tokens
        );
    }
    matching
}

/// Extract the significant (non-stop-word) tokens from a show title.
/// Used by `filter_results_by_show_title`.
///
/// Stop words are English articles + common prepositions that appear
/// in scene release naming but don't help identify a specific show:
/// `the`, `a`, `an`, `of`, `and`, `in`, `on`, `to`, `at`, `is`.
/// Everything else after lowercasing + splitting on non-alphanumeric is
/// kept as a required token.
fn extract_significant_tokens(title: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &["the", "a", "an", "of", "and", "in", "on", "to", "at", "is"];
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !STOP_WORDS.contains(w))
        .map(String::from)
        .collect()
}

/// 2026-09-05: scene-release language markers → the ISO 639-1 code of the
/// language the release's AUDIO is in.
///
/// A release tagged for a language the show was not made in ships that
/// market's dub and/or only that market's subtitles. That is how Star City
/// S01E06 reached the screen with six French subtitle tracks and no English
/// one: Torrentio's top two candidates were a Polish AI-dub (903 seeds) and a
/// French `MULTI` (174 seeds), and the plain English release sat third at 166
/// seeds — the ranker sorted on seeds, resolution and codec, and had no notion
/// of language at all.
///
/// Tokens match EXACTLY against the release name split on scene separators
/// (`.` `-` `_` space), never as substrings. Substring matching is what makes
/// this class of table dangerous: `PL` inside `SAMPLE`, `IT` inside `WITH`.
/// `DL` is deliberately ABSENT even as an exact token — German releases use it
/// for "Dual Language", but `WEB-DL` splits to `WEB` + `DL`, so including it
/// would demote essentially every web release in existence.
///
/// Two-letter codes are absent for the same reason, with two exceptions that
/// real lists carry as language tags and nothing else: `PL`, and `RU` (2026-10-06,
/// `Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv`). `IT` is an iTunes source tag
/// and `DE` a Spanish word (`La.casa.de.papel`), both seen in the same lists.
///
/// Subtitle-only tags (`VOSTFR`, `PLSUB`, ...) live in `subtitle_marker`: they
/// name a language the release is subtitled in, which is not a dub.
fn release_language_marker(token: &str) -> Option<&'static str> {
    Some(match token {
        "ENG" | "ENGLISH" => "en",
        "FRENCH" | "TRUEFRENCH" | "VFF" | "VFQ" => "fr",
        "GERMAN" | "DEUTSCH" => "de",
        "ITA" | "ITALIAN" => "it",
        "SPANISH" | "ESPANOL" | "CASTELLANO" | "LATINO" | "DOBLADA" | "DOBLADO" => "es",
        "PL" | "POLISH" | "PLDUB" | "LEKTOR" | "DUBBINGPL" => "pl",
        "RU" | "RUS" | "RUSSIAN" | "RUDUB" => "ru",
        "UKR" | "UKRAINIAN" => "uk",
        "PORTUGUESE" | "DUBLADO" | "NACIONAL" => "pt",
        // One code for the three: Torrentio flags them all with the same flag,
        // and `same_language` treats the Indian languages as one family.
        "HINDI" | "HIN" | "TAMIL" | "TELUGU" => "hi",
        "KOREAN" => "ko",
        "JAPANESE" => "ja",
        "CZECH" | "DABING" => "cs",
        "HUNGARIAN" => "hu",
        "TURKISH" => "tr",
        "ARABIC" => "ar",
        "SWEDISH" => "sv",
        "DANISH" => "da",
        "NORWEGIAN" => "no",
        "FINNISH" => "fi",
        "DUTCH" => "nl",
        _ => return None,
    })
}

/// Three-letter language codes that are also names and ordinary words: `Dan`,
/// `Nor`, and `Chi` in the Italian episode title `Silo.3x01.Chi.Sei.Tu`. They
/// count ONLY as a sign that the title's OWN language is named
/// (`...2023.iTA-DAN.Bluray...` on a Danish film, `...ITA.KOR...` on a Korean
/// one), never as a sign of a foreign one, so a stray word can clear a release
/// but cannot condemn it.
fn weak_language_code(token: &str) -> Option<&'static str> {
    Some(match token {
        "KOR" => "ko",
        "GER" | "DEU" => "de",
        "SPA" | "ESP" | "LAT" => "es",
        "NOR" => "no",
        "DAN" => "da",
        "FRE" | "FRA" => "fr",
        "JAP" | "JPN" => "ja",
        "SWE" => "sv",
        "FIN" => "fi",
        "POR" => "pt",
        "TUR" => "tr",
        "DUT" | "NLD" => "nl",
        "CZE" => "cs",
        "HUN" => "hu",
        "POL" => "pl",
        "CHI" | "ZHO" => "zh",
        _ => return None,
    })
}

/// A language named inside a subtitle list (`Sub Ita Eng`, `SUBS: FR EN ES`,
/// `Napisy PL`), where the two-letter codes are safe because the list says what
/// they are.
fn listed_subtitle_language(token: &str) -> Option<&'static str> {
    release_language_marker(token)
        .or_else(|| weak_language_code(token))
        .or_else(|| {
            Some(match token {
                "EN" => "en",
                "FR" => "fr",
                "DE" => "de",
                "ES" => "es",
                "IT" => "it",
                "PT" => "pt",
                "NL" => "nl",
                "DK" => "da",
                "SE" => "sv",
                "NO" => "no",
                "FI" => "fi",
                "HU" => "hu",
                "CZ" => "cs",
                "TR" => "tr",
                _ => return None,
            })
        })
}

/// A token that says SUBTITLES, and the language it names when it names one.
/// `Some((language, bare))`; `bare` is a plain word (`Sub`, `Subs`, `Napisy`)
/// whose language, if any, is the token next to it.
///
/// A subtitle language is not an audio language. Without this, the German-audio
/// `Babylon.Berlin.S05e01.Fansub.Vostfr` and the English-audio Silo pack titled
/// `... / Napisy PL` would both read as dubs.
fn subtitle_marker(token: &str) -> Option<(Option<&'static str>, bool)> {
    match token {
        "SUB" | "SUBS" | "SUBBED" | "SUBTITLE" | "SUBTITLES" | "SUBTITLED" | "NAPISY"
        | "SOTTOTITOLI" | "LEGENDAS" | "UNTERTITEL" | "TITULKY" | "FELIRAT" | "SUBTITULOS"
        | "SUBTITULADO" => return Some((None, true)),
        "VOSTFR" => return Some((Some("fr"), false)),
        "LEGENDADO" => return Some((Some("pt"), false)),
        "NORDIC" => return Some((Some("sv"), false)),
        _ => {}
    }
    // `SweSub`, `PLSUB`, `HUNSUB`, `ENGsubs`, `eSubs`, `MSubs`, `Fansub`, `Multisub`.
    for suffix in ["SUBS", "SUB"] {
        if let Some(prefix) = token.strip_suffix(suffix).filter(|p| !p.is_empty()) {
            let language = match prefix {
                "E" => Some("en"),
                _ => listed_subtitle_language(prefix),
            };
            return Some((language, false));
        }
    }
    // `subITA`, `SUBFRENCH`, `SUBESPANOL`.
    let rest = token.strip_prefix("SUB")?;
    let language = release_language_marker(rest).or_else(|| weak_language_code(rest))?;
    Some((Some(language), false))
}

/// A token that says the audio was replaced. Several are language markers too
/// (`LEKTOR` is a Polish voice-over, `DUBLADO` a Portuguese dub).
fn is_dub_word(token: &str) -> bool {
    matches!(
        token,
        "DUB"
            | "DUBBED"
            | "DUBBING"
            | "RUDUB"
            | "PLDUB"
            | "DUBBINGPL"
            | "DUBLADO"
            | "DOBLADA"
            | "DOBLADO"
            | "LEKTOR"
            | "DABING"
    )
}

/// Markers that mean "packaged for several markets at once". The original
/// audio is usually still in the file — the MULTI release of Star City S01E06
/// carried English EAC-3 alongside French AC-3 — but the SUBTITLE set is the
/// other market's, which is the half that bites.
fn is_multi_language_marker(token: &str) -> bool {
    matches!(token, "MULTI" | "MULTI4" | "MULTI6" | "MULTILANG" | "DUAL")
}

/// Split a release name into uppercase scene tokens.
fn release_tokens(title: &str) -> Vec<String> {
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_uppercase())
        .collect()
}

/// Two language codes that name the same thing for this purpose. TMDB and
/// Torrentio do not use one vocabulary: TMDB says `cn` for Cantonese and `ta` /
/// `te` for Tamil and Telugu, where Torrentio prints one flag for Chinese and
/// one for every Indian language.
fn same_language(a: &str, b: &str) -> bool {
    const FAMILIES: [&[&str]; 3] = [
        &["hi", "ta", "te", "ml", "kn", "bn", "mr", "pa", "ur", "gu"],
        &["zh", "cn"],
        &["no", "nb", "nn"],
    ];
    a == b
        || FAMILIES
            .iter()
            .any(|family| family.contains(&a) && family.contains(&b))
}

/// The language a Torrentio flag stands for: the flag's two-letter country code,
/// except where a country and its language are spelled differently.
fn flag_language(country: &str) -> String {
    match country {
        "GB" | "US" => "en",
        "MX" => "es",
        "KR" => "ko",
        "JP" => "ja",
        "CN" | "TW" => "zh",
        "BR" => "pt",
        "DK" => "da",
        "SE" => "sv",
        "CZ" => "cs",
        "IN" => "hi",
        "UA" => "uk",
        "GR" => "el",
        "IL" => "he",
        "SA" => "ar",
        "IR" => "fa",
        "VN" => "vi",
        "MY" => "ms",
        "RS" => "sr",
        "SI" => "sl",
        "EE" => "et",
        other => return other.to_ascii_lowercase(),
    }
    .to_string()
}

/// The two parts of a Torrentio stream title that say what language a release
/// is in, besides its file name:
///
/// ```text
/// Babylon.Berlin.S05.1080p.Ru.Ultradox            <- the torrent's own title
/// Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv     <- the file, for a pack
/// 👤 17 💾 1.48 GB ⚙️ EXT
/// 🇷🇺                                             <- Torrentio's language line
/// ```
///
/// Returns the title lines joined, and the language line decoded: one ISO 639-1
/// code per flag, and `dubbed`, `multi-audio`, `dual-audio`, `multi-subs` for the
/// four labels Torrentio prints there. 409 of 573 releases across 14 lists
/// recorded on 2026-10-06 carried the line; before that day spela threw it away.
fn parse_torrentio_languages(title: &str) -> (String, Vec<String>) {
    let lines: Vec<&str> = title.split('\n').collect();
    let Some(meta) = lines.iter().position(|l| l.contains('👤')) else {
        return (lines.first().copied().unwrap_or("").to_string(), Vec::new());
    };
    let mut languages: Vec<String> = Vec::new();
    for part in lines[meta + 1..].iter().flat_map(|l| l.split(" / ")) {
        let label = match part.trim().to_ascii_lowercase().as_str() {
            "dubbed" => Some("dubbed"),
            "multi audio" => Some("multi-audio"),
            "dual audio" => Some("dual-audio"),
            "multi subs" => Some("multi-subs"),
            _ => None,
        };
        if let Some(label) = label {
            languages.push(label.to_string());
            continue;
        }
        // A flag is two REGIONAL INDICATOR letters, U+1F1E6 (A) to U+1F1FF (Z).
        let letters: Vec<char> = part
            .chars()
            .filter_map(|c| {
                let offset = (c as u32).checked_sub(0x1F1E6).filter(|o| *o < 26)?;
                char::from_u32('A' as u32 + offset)
            })
            .collect();
        for pair in letters.chunks_exact(2) {
            let language = flag_language(&pair.iter().collect::<String>());
            if !languages.contains(&language) {
                languages.push(language);
            }
        }
    }
    (lines[..meta].join(" "), languages)
}

/// What one release name says about its languages.
#[derive(Default)]
struct LanguageScan {
    /// Languages named as audio.
    audio: Vec<&'static str>,
    /// Languages named as subtitles.
    subs: Vec<&'static str>,
    /// `weak_language_code` hits: evidence for the original language only.
    weak: Vec<&'static str>,
    multi: bool,
    dub_word: bool,
}

impl LanguageScan {
    /// Read one name. A language is a SUBTITLE language when it sits in a
    /// subtitle list (`Sub Ita Eng`, `Napisy PL`), directly before a bare
    /// subtitle word (`ENG.SUB`, `English subs`), or inside a compound marker
    /// (`VOSTFR`, `SweSub`). Everywhere else it is audio.
    fn read(&mut self, name: &str) {
        enum Tag {
            Audio(&'static str),
            Sub(&'static str),
            Weak(&'static str),
            Multi,
            Other,
        }
        let mut tags: Vec<Tag> = Vec::new();
        let mut in_subtitle_list = false;
        for token in release_tokens(name) {
            let token = token.as_str();
            self.dub_word |= is_dub_word(token);
            if let Some((language, bare)) = subtitle_marker(token) {
                if bare {
                    match tags.last_mut() {
                        Some(tag @ (Tag::Audio(_) | Tag::Weak(_))) => {
                            let (Tag::Audio(l) | Tag::Weak(l)) = *tag else {
                                unreachable!()
                            };
                            *tag = Tag::Sub(l);
                        }
                        // `Multi Subs`: several subtitle tracks, not several audio ones.
                        Some(tag @ Tag::Multi) => *tag = Tag::Other,
                        _ => {}
                    }
                }
                tags.push(language.map_or(Tag::Other, Tag::Sub));
                in_subtitle_list = true;
                continue;
            }
            if in_subtitle_list {
                if let Some(language) = listed_subtitle_language(token) {
                    tags.push(Tag::Sub(language));
                    continue;
                }
                in_subtitle_list = false;
            }
            tags.push(if let Some(language) = release_language_marker(token) {
                Tag::Audio(language)
            } else if let Some(language) = weak_language_code(token) {
                Tag::Weak(language)
            } else if is_multi_language_marker(token) {
                Tag::Multi
            } else {
                Tag::Other
            });
        }
        for tag in tags {
            match tag {
                Tag::Audio(l) => self.audio.push(l),
                Tag::Sub(l) => self.subs.push(l),
                Tag::Weak(l) => self.weak.push(l),
                Tag::Multi => self.multi = true,
                Tag::Other => {}
            }
        }
    }
}

/// How a release's languages fit the title's own.
pub(crate) struct LanguageFit {
    /// Lower is better.
    ///
    ///   0 → clean: no foreign language named, or the title's OWN language named
    ///        (a `FRENCH` tag on a French film is the right release)
    ///   1 → multi-language packaging: original audio usually present, foreign subs
    ///   2 → FOR another language: a dub, or the original with foreign subtitles
    pub bucket: u32,
    /// `Some` when the release is a dub: the languages it is tagged for, upper
    /// case, empty when it says only `DUBBED`. See `TorrentResult::dub`.
    pub dub: Option<Vec<String>>,
}

/// Judge one search result. Reads three things: the file name, the torrent's
/// own title, and Torrentio's language line.
pub(crate) fn language_fit(r: &TorrentResult, original_language: Option<&str>) -> LanguageFit {
    language_fit_of(&r.title, &r.torrent_title, &r.languages, original_language)
}

/// The language tier for a bare release name. `original_language` is TMDB's
/// `original_language` for the title. `None` falls back to `"en"` — nearly
/// everything watched here is English-original, and a bare `rank_results_mut`
/// call (CLI, tests) has no show context.
#[cfg_attr(not(test), allow(dead_code))] // the ranker reads `language_fit` whole
pub(crate) fn language_fit_bucket(title: &str, original_language: Option<&str>) -> u32 {
    language_fit_of(title, "", &[], original_language).bucket
}

/// 2026-10-06 anchor: Play on Babylon Berlin S05E01 opened a Russian dub.
/// `Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv` named its language with a tag
/// the table did not hold, so it counted as clean and won on size against the
/// German broadcaster's own `...1080p.ARD.WEB-DL.mp4`. Torrentio had printed a
/// Russian flag on that very result; the line was parsed for seeds and size and
/// the rest of it dropped.
///
/// A release is a DUB when all four hold:
///
///   - the title's original language is known (`original_language` is `Some`);
///   - that language is named nowhere: not as audio, not by a flag, not by a
///     three-letter code;
///   - nothing says the file carries several audio tracks (`MULTI`, `DUAL`,
///     Torrentio's `Multi Audio` / `Dual Audio`), which usually means the dub
///     PLUS the original;
///   - another language is named as AUDIO or flagged, or the release says
///     `DUBBED` outright. A language that the name itself explains as a subtitle
///     language does not count, flag or no flag.
///
/// Measured on 573 real releases across 14 titles in six original languages
/// (2026-10-06): 90 marked. Known to mark too much in one case, and accepted:
/// a flag is Torrentio's reading of the torrent's page, so a Russian-tracker
/// remux that also carries the original track is marked when its title names
/// only Russian. A marked release is still listed and still plays on a tap; an
/// unmarked dub plays by itself, which is the failure that was reported.
fn language_fit_of(
    name: &str,
    torrent_title: &str,
    torrentio: &[String],
    original_language: Option<&str>,
) -> LanguageFit {
    let orig = original_language.unwrap_or("en").to_ascii_lowercase();
    let mut scan = LanguageScan::default();
    scan.read(name);
    scan.read(torrent_title);
    let mut flags: Vec<&str> = Vec::new();
    for tag in torrentio {
        match tag.as_str() {
            "dubbed" => scan.dub_word = true,
            "multi-audio" | "dual-audio" => scan.multi = true,
            "multi-subs" => {}
            code => flags.push(code),
        }
    }
    let foreign = |l: &&str| !same_language(l, &orig);
    let has_orig = scan
        .audio
        .iter()
        .chain(&scan.weak)
        .chain(&flags)
        .any(|l| same_language(l, &orig));
    // Named as a subtitle language and never as audio: a flag for it is
    // explained, and is no sign of a dub.
    let subtitle_only = |l: &&str| scan.subs.contains(l) && !scan.audio.contains(l);
    let mut foreign_audio: Vec<&str> = scan
        .audio
        .iter()
        .copied()
        .chain(flags.iter().copied().filter(|l| !subtitle_only(l)))
        .filter(foreign)
        .collect();
    foreign_audio.sort_unstable();
    foreign_audio.dedup();
    let names_a_foreign_language = scan
        .audio
        .iter()
        .chain(&scan.subs)
        .chain(&flags)
        .any(foreign);

    // A foreign marker ALONGSIDE the show's own language is a dual-language
    // release — `...DDP5.1.ENG.Atmos.ITA.H265...` names English Atmos AND
    // Italian — so the original audio is documented as present, spela's audio
    // picker selects it by `original_language`, and the English subtitle now
    // comes from OpenSubtitles regardless of what the file ships. It is
    // therefore CLEAN, not a compromise (2026-09-05).
    //
    // That correction has a real cost if you get it wrong in the other
    // direction, which is why it is scoped this tightly: demoting these was
    // costing about 20% of bitrate for nothing. The 2.78 GB ENG+ITA release of
    // Star City S01E08 carries 1440 bytes/pixel against the clean winner's
    // 1207, and was ranking below it purely for naming a second language.
    //
    // `MULTI` stays at 1. It does not say WHICH languages, so nothing about it
    // documents the original as present — and a French `MULTI` reaching the
    // screen with six French subtitle tracks and no English one is the incident
    // this whole tier was forged from.
    let for_another_language = !has_orig && (names_a_foreign_language || scan.dub_word);
    let bucket = match (for_another_language, scan.multi) {
        (true, _) => 2,      // a dub, or foreign subtitles, original not named
        (false, true) => 1,  // MULTI: unnamed languages
        (false, false) => 0, // clean, or dual-language with the original named
    };
    let is_dub = original_language.is_some()
        && for_another_language
        && !scan.multi
        && (!foreign_audio.is_empty() || scan.dub_word);
    LanguageFit {
        bucket,
        dub: is_dub.then(|| {
            foreign_audio
                .iter()
                .map(|l| l.to_ascii_uppercase())
                .collect()
        }),
    }
}

/// The languages TMDB says are spoken in a title: `spoken_languages` (films and
/// series) and `languages` (series only), lower case, first mention kept.
pub(crate) fn tmdb_spoken_languages(detail: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let codes = detail["spoken_languages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["iso_639_1"].as_str())
        .chain(
            detail["languages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l.as_str()),
        );
    for code in codes {
        let code = code.to_ascii_lowercase();
        if !code.is_empty() && !out.contains(&code) {
            out.push(code);
        }
    }
    out
}

/// The audio languages one release names: as audio in its names, by a
/// three-letter code, or by a Torrentio flag the names do not explain as a
/// subtitle language. The same reading `language_fit_of` makes.
fn audio_languages_named(r: &TorrentResult) -> Vec<String> {
    let mut scan = LanguageScan::default();
    scan.read(&r.title);
    scan.read(&r.torrent_title);
    let subtitle_only = |l: &str| scan.subs.contains(&l) && !scan.audio.contains(&l);
    let mut out: Vec<String> = scan
        .audio
        .iter()
        .chain(&scan.weak)
        .map(|l| l.to_string())
        .chain(
            r.languages
                .iter()
                .filter(|t| {
                    !matches!(
                        t.as_str(),
                        "dubbed" | "multi-audio" | "dual-audio" | "multi-subs"
                    ) && !subtitle_only(t)
                })
                .cloned(),
        )
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Fewer releases than this decide nothing about a title's audio language.
const MIN_RELEASES_FOR_AUDIO_LANGUAGE: usize = 6;

/// The language a title's ORIGINAL audio is labelled by, when it is not TMDB's
/// `original_language`. `None` leaves TMDB's answer standing.
///
/// 2026-12-04 anchor: Pachinko is an American production spoken mostly in
/// Korean, with Japanese and English. TMDB gives `original_language: en`, so
/// every release labelled Korean, Apple's original mix, was marked `KO dub` and
/// sank below thin English-labelled sources, and VLC was asked for English: the
/// Rutracker copy carries a Russian dub (default) and the Korean original, no
/// English, so VLC played Russian. The release list knows better: the
/// episode's 49 releases on Torrentio named Korean 31 times and English 3 times.
///
/// A spoken language replaces the original when all three hold:
///
///   - TMDB lists it among the title's spoken languages, so a language a dub
///     tracker floods the list with is never a candidate unless it is spoken in
///     the title (Shōgun: half its releases name Russian, which is not spoken);
///   - at least half of the releases name it as audio;
///   - more releases name it than name TMDB's original language. Squid Game
///     lists English as spoken and many releases name English (the dub), but
///     more name Korean, which is already its original (a rough count of its
///     first 40 listed: Korean 35, English 26).
///
/// Measured on the recorded lists (2026-12-04, the tests below): Pachinko
/// fires (Korean 31 of 49). Tenet does not: Russian and Ukrainian are spoken
/// in it and a Russian tracker lists many copies, 40 of 374. Shōgun does not,
/// although Russian is named by 146 of its 263 releases: Russian is not spoken
/// in it, which is the guard that matters most.
pub(crate) fn original_audio_language(
    tmdb_original: Option<&str>,
    spoken: &[String],
    results: &[TorrentResult],
) -> Option<String> {
    let orig = tmdb_original?.to_ascii_lowercase();
    if results.len() < MIN_RELEASES_FOR_AUDIO_LANGUAGE {
        return None;
    }
    let named: Vec<Vec<String>> = results.iter().map(audio_languages_named).collect();
    let count = |l: &str| {
        named
            .iter()
            .filter(|n| n.iter().any(|x| same_language(x, l)))
            .count()
    };
    let orig_count = count(&orig);
    spoken
        .iter()
        .map(|l| l.to_ascii_lowercase())
        .filter(|l| !same_language(l, &orig))
        .map(|l| {
            let c = count(&l);
            (l, c)
        })
        .filter(|(_, c)| c * 2 >= results.len() && *c > orig_count)
        .max_by_key(|(_, c)| *c)
        .map(|(l, _)| l)
}

impl ShowInfo {
    /// Replace `original_language` with the language the releases show the
    /// original audio is labelled by, keeping TMDB's in `tmdb_original_language`.
    /// Everything downstream reads `original_language`: which releases are dubs,
    /// which track VLC and the transcoder pick.
    pub(crate) fn adopt_original_audio_language(&mut self, results: &[TorrentResult]) {
        if let Some(l) = original_audio_language(
            self.original_language.as_deref(),
            &self.spoken_languages,
            results,
        ) {
            tracing::info!(
                title = %self.title,
                tmdb = ?self.original_language,
                audio = %l,
                "original audio is labelled by another spoken language"
            );
            self.tmdb_original_language = self.original_language.replace(l);
        }
    }
}

/// Pixel count per raw resolution bucket, for judging whether a release's bitrate
/// is actually backed by the resolution it claims. `None` for an unclassified
/// title, where no such judgement is possible.
fn pixels_for_res_tier(tier: u32) -> Option<f64> {
    Some(match tier {
        0 => 1920.0 * 1080.0,
        1 => 1280.0 * 720.0,
        2 => 854.0 * 480.0,
        3 => 3840.0 * 2160.0,
        _ => return None,
    })
}

/// May a race substitute `candidate` for the source the viewer chose?
///
/// A race is a DELIVERY test, and it may only compare candidates that are
/// INTERCHANGEABLE. Two different resolutions are not: whichever one wins, the
/// viewer ends up watching a picture they did not pick. Racing predates the
/// quality tiers and took every lower-ranked source as a candidate, so a smaller
/// file with a fuller swarm won essentially every time — which is the shape of a
/// race, not a fault in it.
///
/// Anchor 2026-09-06, The Diplomat S03E07: the 5-seed 5.64 GB 2160p was tapped
/// explicitly, racing fired four seconds later because 5 < the 100-seed race
/// threshold, and the 2.41 GB 1080p "won". The journal reads `race (vlc): result
/// #2 won, switching from #1`, and the episode played at 1080p / 6.65 Mbps. The
/// seed bar had been removed that morning precisely so a thin 4K could be
/// reached; the racer then took it away again, one layer down.
///
/// So the rescue may go sideways or up, never down. An unknown resolution is not
/// a substitute for a known one — it cannot be shown to be equivalent, and a race
/// that cannot prove equivalence must not switch.
pub fn race_candidate_is_not_a_downgrade(candidate_title: &str, chosen_title: &str) -> bool {
    // A cam copy is never a substitute for a real source, whatever it calls its
    // resolution (2026-10-04). Between two cams the ordinary rule applies.
    if is_cam_source(candidate_title) && !is_cam_source(chosen_title) {
        return false;
    }
    let chosen_px = pixels_for_res_tier(resolution_tier(chosen_title));
    let cand_px = pixels_for_res_tier(resolution_tier(candidate_title));
    match (chosen_px, cand_px) {
        // Nothing to protect: the chosen source's resolution is unreadable, so any
        // candidate is as good a guess as it was.
        (None, _) => true,
        (Some(_), None) => false,
        (Some(chosen), Some(cand)) => cand >= chosen,
    }
}

/// Is `other` the same picture as `pick`, so that whichever opens first may be played?
///
/// The same resolution, and between seven tenths and one and a half times its bytes once
/// the codec is counted. A copy that plays only by hand is nobody's equal.
pub(crate) fn is_an_equal_release(other: &TorrentResult, pick: &TorrentResult) -> bool {
    if other.plays_only_by_hand()
        || resolution_tier(&other.title) != resolution_tier(&pick.title)
        || pixels_for_res_tier(resolution_tier(&pick.title)).is_none()
    {
        return false;
    }
    match (weighted_bytes(other), weighted_bytes(pick)) {
        (Some(o), Some(p)) => (0.7..=1.5).contains(&(o / p)),
        _ => false,
    }
}

/// Bytes per pixel for a release: size divided by the pixels its resolution
/// implies. Runtime cancels out because every candidate in one search is the same
/// minutes, so this is a clean proxy for bits-per-pixel-per-frame — which is what
/// compression artefacts are made of.
/// How much more picture HEVC gets from the same bytes, against H.264.
///
/// Published comparisons put the saving between 35% and 52% for equal perceptual
/// quality, so 1.7x is the conservative end of that range rather than the flattering
/// one — this number decides whether a 4K is allowed through, and being generous with
/// it would wave through genuinely starved releases.
const HEVC_EFFICIENCY_OVER_H264: f64 = 1.7;

/// Bytes per pixel, **weighted by what the codec does with a byte**.
///
/// The unweighted form compares a 4K HEVC against a 1080p H.264 as though a byte meant
/// the same thing in both, and it does not. Deadloch S01E01, 2026-09-13: the two 2160p
/// sources measured 0.47 and 0.49 against a 0.50 floor and were both refused, so Auto
/// picked a 3.28 GB 1080p H.264 over a 6.22 GB 2160p HDR WEB-DL from Amazon. Losing by
/// 3% and 1% was the tell — the comparison, not the releases, was wrong: at 1.7x
/// efficiency that 4K carries the equivalent of 0.80, comfortably clear.
///
/// The weight is applied where the bytes are counted rather than at the floor, so every
/// reader of this value gets the corrected comparison and the floor stays one number.
fn bytes_per_pixel(r: &TorrentResult) -> Option<f64> {
    let px = pixels_for_res_tier(resolution_tier(&r.title))?;
    weighted_bytes(r).map(|b| b / px)
}

/// A release's size in H.264-equivalent bytes: what its bytes are worth as
/// picture, whatever codec they are in.
fn weighted_bytes(r: &TorrentResult) -> Option<f64> {
    let bytes = crate::server::parse_size_to_bytes(&r.size)?;
    let weight = if is_hevc_from_title(&r.title) {
        HEVC_EFFICIENCY_OVER_H264
    } else {
        1.0
    };
    (bytes > 0).then(|| bytes as f64 * weight)
}

/// The bitrate at which a picture is GOOD ENOUGH for its resolution, in
/// H.264-equivalent megabits per second (an HEVC release needs this divided by
/// `HEVC_EFFICIENCY_OVER_H264`: about 17.6 Mbps at 2160p, 5.3 at 1080p).
///
/// Past this level more bytes buy almost nothing the eye can use, while every
/// cost of a release keeps growing with its size: the wait before it opens, the
/// swarm it needs, and the room it takes in a 100 GB cache. So size counts UP TO
/// here and no further (see tier 5 in `rank_key`).
///
/// Anchor 2026-10-04, Project Hail Mary, 45 releases at 2160p. With no ceiling
/// the native pick was a 75.71 GB disc remux at 65 Mbps with 26 seeds, while two
/// streaming-grade 4Ks at 20 and 24 Mbps had 1,049 and 1,036 seeds. Fredrik:
/// "big enough but not too fat".
///
/// The 2160p level is set from what he has chosen and been content with (Star
/// City S01E08 at about 24 Mbps, The Diplomat S03E07 at 19). The 1080p level
/// sits above what he rejected (5.2 Mbps "still visibly compressed") and below
/// the best a streaming service sends (about 10 Mbps H.264), so that a service's
/// own top copy counts as enough at BOTH resolutions. They are starting values,
/// to be moved by watching.
///
/// Each level sits in a GAP between classes of release, never on top of one.
/// 11 Mbps was tried first for 1080p and put the whole streaming class 9% under
/// the line (two real 11.8 GB copies at 10.0 Mbps): a verdict that close to its
/// own threshold says the threshold is in the wrong place, not that the
/// releases are borderline.
///
/// `None` for an unreadable resolution: no judgement is possible, so size ranks
/// it as before.
fn enough_mbps(res_tier: u32) -> Option<f64> {
    Some(match res_tier {
        0 => ENOUGH_1080P_MBPS,
        1 => 4.5,
        2 => 2.3,
        3 => ENOUGH_2160P_MBPS,
        _ => return None,
    })
}
const ENOUGH_2160P_MBPS: f64 = 30.0;
const ENOUGH_1080P_MBPS: f64 = 9.0;

/// Does this release carry enough bitrate for its resolution? `runtime_secs` is
/// what turns its size into a bitrate.
///
/// The precondition, written down because the candidate that breaks it is the one
/// to look for: SIZE ÷ RUNTIME IS PICTURE BITRATE only when the file is one
/// playthrough of the film and its bytes are picture. A disc image is not (tier
/// 0 handles it), and neither is an upscale, a 3D double-frame encode or a
/// release carrying six lossless audio tracks. Before the ceiling such a file
/// LED the list for being fat. Now the worst it can do is tie.
fn is_enough(r: &TorrentResult, runtime_secs: f64) -> bool {
    let (Some(enough), Some(bytes)) = (enough_mbps(resolution_tier(&r.title)), weighted_bytes(r))
    else {
        return false;
    };
    runtime_secs > 0.0 && bytes * 8.0 / runtime_secs / 1e6 >= enough
}

/// The best bytes-per-pixel any 1080p candidate in this search reaches — the
/// yardstick a 2160p release is measured against, since 1080p is what it would
/// otherwise displace. Computed in a pre-pass so the comparator stays a pure
/// function of per-result values.
///
/// 2026-10-04: CAPPED at the 1080p "good enough" level when a runtime is known
/// (`ceiling_secs`). The yardstick was the MAXIMUM, so the fattest 1080p in the
/// list set the bar for every 4K: on Project Hail Mary a 41 GB and a 40 GB 1080p
/// made a 27.59 GB 4K HEVC score 0.29 of the reference and a 39.79 GB one 0.41,
/// both under the 0.5 floor, and every 4K that was not a disc remux ranked below
/// ALL 1080p. A 4K has to beat a GOOD 1080p, not a remux.
fn best_1080p_bytes_per_pixel(results: &[TorrentResult], ceiling_secs: Option<f64>) -> Option<f64> {
    let best = results
        .iter()
        // A cam copy's bytes are not picture, so it cannot set the bar for one.
        .filter(|r| resolution_tier(&r.title) == 0 && !r.plays_only_by_hand())
        .filter_map(bytes_per_pixel)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a: f64| a.max(v)))
        })?;
    Some(match ceiling_secs {
        Some(secs) => best.min(ENOUGH_1080P_MBPS * 1e6 / 8.0 * secs / (1920.0 * 1080.0)),
        None => best,
    })
}

/// A 2160p release is STARVED when its bytes-per-pixel falls below this fraction
/// of the best 1080p on offer, and is then ranked BELOW that 1080p instead of
/// above it. Without this the resolution CLASS alone would decide, and a thin
/// 3 GB 2160p would outrank a 5 GB 1080p of the same episode purely for saying
/// 2160 in its name — the opposite of wanting a crisp picture.
///
/// Half, rather than one, because equal perceived quality does NOT need equal
/// bits per pixel: larger frames encode more efficiently per pixel (more spatial
/// correlation to exploit), and the working rule of thumb is that 2160p needs
/// roughly 2 to 2.5x the bitrate of 1080p for parity, not the 4x its pixel count
/// would suggest. Parity therefore sits near half the bytes-per-pixel.
///
/// Checked against the real Star City S01E08 list: the 11.85 GB 2160p is about
/// 24 Mbps and 1532 bytes/pixel against the best 1080p's 2643, a ratio of 0.58 —
/// a genuine 4K, and it passes. A hypothetical 4 GB 4K of the same episode lands
/// at 519, a ratio of 0.20, and is correctly demoted: it carries less data per
/// pixel than even the 1.00 GB 1080p rip.
const STARVED_4K_FRACTION: f64 = 0.5;

fn is_starved_4k(r: &TorrentResult, best_1080p_bpp: Option<f64>) -> bool {
    if resolution_tier(&r.title) != 3 {
        return false;
    }
    // No 1080p to compare against, or no size to compare with: no judgement.
    let (Some(reference), Some(bpp)) = (best_1080p_bpp, bytes_per_pixel(r)) else {
        return false;
    };
    bpp < reference * STARVED_4K_FRACTION
}

// REMOVED 2026-09-06 — the seed-viability bar that used to demote a thin-swarm
// resolution below every viable lower one. Kept as a note rather than deleted
// silently, because it looks like an obvious thing to add back.
//
// It was 50 for the transcoding target and 20 for native, and it was a PREDICTION
// about delivery in a system that MEASURES delivery: racing fires below
// `race_seed_threshold` and tries the alternatives for real, the stall gate
// condemns a source that sends nothing, and the remote rotates past three dead
// ones. Seed count is a tracker-scrape claim rather than deliverable capacity —
// a "344-seed" release once connected three real peers at 0 B/s — so the bar
// excluded real candidates on a number that does not mean what it says.
//
// Seeds still decide the final tiebreak. They prefer; they no longer exclude.
// See `effective_res_tier_full` for the full reasoning.

/// Bitrate preference, expressed through FILE SIZE.
///
/// Within one search every candidate is the same episode or film, so runtime is
/// constant and size IS bitrate — no duration lookup needed, and none is
/// available for a TV episode anyway.
///
/// Returned as a per-result BAND rather than compared pairwise with a ratio
/// threshold, because a pairwise threshold is the documented non-transitive
/// comparator trap this ranker was already bitten by (see `effective_res_tier`).
/// Bands step by 1.5x, so a release must be about half again as large to win
/// one — ordinary encode-to-encode variation stays a tie and falls through to
/// seeds. Lower is better, matching every other tier.
///
/// Anchor (Star City S01E08, 2026-09-05, real sizes from the live search): a
/// 1.00 GB x265 at roughly 2.1 Mbps was winning on seed count alone, and read as
/// visibly compressed on a 4K monitor at close viewing distance. A 2.33 GB
/// WEB-DL of the same episode with 103 seeds sat two rows below it.
pub(crate) fn size_tier(r: &TorrentResult) -> u32 {
    // 1.25x steps: a release must be about a quarter larger to win a band, so
    // ordinary encode-to-encode variation (measured: 2.33 GB vs 2.60 GB for the
    // same episode) stays a tie and falls through to seeds, while a real step up
    // in bitrate does not. 1.5x was tried first and was too coarse — it tied a
    // 1.00 GB x265 with a 1.30 GB one, a 30% bitrate difference that is visible
    // on this monitor.
    const BAND_STEP: f64 = 1.25;
    // Must exceed the band of the largest release anyone will ever see, or big
    // files clamp together and stop being distinguishable. ln(100 GB)/ln(1.25)
    // is about 114, so 140 leaves headroom and still leaves room below zero for
    // nothing to hit the floor.
    const WORST: u32 = 140;
    match crate::server::parse_size_to_bytes(&r.size) {
        Some(bytes) if bytes > 0 => {
            let band = ((bytes as f64).ln() / BAND_STEP.ln()).floor() as i64;
            (WORST as i64 - band).clamp(0, WORST as i64) as u32
        }
        // An unparseable or absent size must not win by accident. Ranking it
        // last within its resolution bucket is the honest answer: we know
        // nothing about it, and there is always another candidate.
        _ => WORST,
    }
}

/// Classify a torrent title into a RAW resolution bucket. This is a pure
/// reading of the release name and carries NO policy about which resolution is
/// wanted — that belongs to `effective_res_tier`, which is target-scoped.
///
///   0 → 1080p     1 → 720p     2 → 480p
///   3 → 2160p / 4K / UHD       4 → unknown / anything else
///
/// Pattern matches are tolerant to the usual scene release separators:
/// `1080p`, `1080P`, `1080 p`, `1080.p`. 2160p also matches `4k` / `4K`
/// / `uhd` tags. Called on lowercased title internally.
///
/// 2026-09-05, correcting a note that stood here since Apr 15: this doc used to
/// bake the "1080p target, 4K demoted" house policy into the bucket numbers
/// and told the next reader that flipping them was "the only change needed" for
/// 4K. Both halves were wrong by then. The policy is now per-target and lives in
/// `effective_res_tier` (a Chromecast wants 1080p, the Mac monitor wants 2160p,
/// from the same list), and resolution was never the only lever anyway: the
/// codec tier and the bitrate tier both bear on how sharp the result looks.
pub(crate) fn resolution_tier(title: &str) -> u32 {
    let lower = title.to_lowercase();
    // Normalize separator before `p` so `1080 p` / `1080.p` count.
    let res_match = |needle: &str| -> bool {
        if lower.contains(needle) {
            return true;
        }
        let with_space = needle.replace('p', " p");
        if lower.contains(&with_space) {
            return true;
        }
        let with_dot = needle.replace('p', ".p");
        lower.contains(&with_dot)
    };
    if res_match("1080p") {
        return 0;
    }
    if res_match("720p") {
        return 1;
    }
    if res_match("480p") {
        return 2;
    }
    if res_match("2160p")
        || lower.contains("4k")
        || lower.contains(" uhd")
        || lower.contains(".uhd")
    {
        return 3;
    }
    4
}

fn is_hevc_from_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    // Collapse any separator between "h" and "265" / "264": space, dot, dash, etc.
    // "h 265", "h.265", "h-265", "h265" all normalize to "h265".
    let collapsed: String = {
        let mut out = String::with_capacity(lower.len());
        let chars: Vec<char> = lower.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            // Look for a "h" followed by separator(s) followed by "265"/"264"
            if chars[i] == 'h' && i + 1 < chars.len() {
                let mut j = i + 1;
                while j < chars.len() && matches!(chars[j], ' ' | '.' | '-' | '_') {
                    j += 1;
                }
                if j + 2 < chars.len()
                    && chars[j] == '2'
                    && chars[j + 1] == '6'
                    && (chars[j + 2] == '5' || chars[j + 2] == '4')
                {
                    out.push('h');
                    out.push('2');
                    out.push('6');
                    out.push(chars[j + 2]);
                    i = j + 3;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    };

    collapsed.contains("x265")
        || collapsed.contains("h265")
        || collapsed.contains("hevc")
        || collapsed.contains("10bit")
        || collapsed.contains("10-bit")
}

/// Detect Dolby Vision profile marker in torrent filename.
///
/// Dolby Vision profiles 5 and 7 embed an RPU NAL unit that NVENC on
/// the server's GTX 1650 cannot decode cleanly. ffmpeg logs "Error parsing DOVI
/// NAL unit" and "RPU validation failed: 0 <= el_bit_depth_minus8 = 32 <= 8"
/// for every frame and the transcode crawls at <1x realtime, which can't
/// sustain a live Chromecast stream. Until/unless we get a GPU that handles
/// DV RPU (or implement a `--strip-dolby-vision` ffmpeg pre-pass), we
/// demote DV titles below their non-DV siblings in the ranker.
///
/// Detection is token-based to avoid matching "DVD" as "DV". Common markers:
/// `DV`, `DoVi`, `Dolby Vision`, `Dolby.Vision`, `DV.P5`, `DV.P7`.
fn has_dolby_vision_in_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    if lower.contains("dolby vision")
        || lower.contains("dolby.vision")
        || lower.contains("dolbyvision")
    {
        return true;
    }
    // Word-boundary check for "dv"/"dovi" so "DVD" / "DVDRip" don't match.
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "dv" || tok == "dovi")
}

/// 2026-11-07: a Dolby Vision release with no ordinary HDR picture underneath, i.e.
/// profile 5, which VLC 3 shows green and purple. Read from the names (file and
/// torrent), since the profile is only in the bytes:
/// - an explicit profile decides (`P5`, `Profile 8`, `Dolby Vision P7`);
/// - otherwise a release that names HDR10, HDR10+, HDR or HLG beside DV is the
///   hybrid kind (profile 8, an HDR10 or HLG picture plus the Dolby layer);
/// - a release that names DV and nothing else is taken to be profile 5. Streaming
///   services ship DV that way (VisionQuest's `DSNP WEB-DL ... DV H 265` measured
///   profile 5), while release groups label their hybrids `DV HDR`.
///
/// A name is a claim: a hybrid labelled only `DV` is demoted wrongly, and costs a
/// 1080p where a 4K would have played. That is the cheaper error of the two.
fn dolby_vision_without_fallback(r: &TorrentResult) -> bool {
    dolby_vision_without_fallback_in(&r.title, &r.torrent_title)
}

/// 2026-11-07: may a copy already on disk stand in for the release the ranker chose?
/// One judge for the list and the disk. Local Bypass matches the EPISODE on disk
/// (title, year, resolution), not the release, so before this it could swap a copy
/// the ranker had pushed down back in: the profile 5 VisionQuest copy over the hybrid
/// that was ranked first, and just as well a dub over the original, or a cam copy.
///
/// The copy is judged by the ranker itself, on the class part of the key
/// (`RankBucket`): another film, Dolby Vision behind the wall, cam, dub, resolution,
/// language. Returns the parts on which it is WORSE than the chosen release; empty
/// means it may be used. Field by field rather than as one ordering, so being better
/// on one part (a hybrid on disk where a profile 5 was chosen by hand) cannot excuse
/// being worse on another (that hybrid being a dub). Size stays the caller's floor:
/// the size tier's bands would refuse a copy only slightly smaller and download it
/// again, which the floor exists to prevent.
pub(crate) fn on_disk_copy_worse_on(
    results: &[TorrentResult],
    chosen: &TorrentResult,
    on_disk: &TorrentResult,
    opts: RankOpts<'_>,
) -> Vec<&'static str> {
    let ctx = RankCtx::for_set(results, opts);
    let (d, c) = (rank_bucket(on_disk, &ctx), rank_bucket(chosen, &ctx));
    let mut worse = Vec::new();
    if d.other_film && !c.other_film {
        worse.push("another film");
    }
    if d.unaddressable && !c.unaddressable {
        worse.push("whole torrent");
    }
    if d.dv_gate && !c.dv_gate {
        worse.push("Dolby Vision");
    }
    if d.cam && !c.cam {
        worse.push("cam copy");
    }
    if d.dub && !c.dub {
        worse.push("dub");
    }
    if d.res > c.res {
        worse.push("resolution");
    }
    if d.lang > c.lang {
        worse.push("language");
    }
    worse
}

/// A result standing for a file already on disk, so the ranker can judge it
/// (`on_disk_copy_worse_on`). The file name is read as the release name and the
/// folder name as the torrent's title, as Torrentio gives them. The resolution is
/// the chosen release's, since Local Bypass only matches that resolution.
pub(crate) fn result_for_file_on_disk(
    file_name: &str,
    dir_name: &str,
    bytes: u64,
    quality: &str,
) -> TorrentResult {
    TorrentResult {
        id: 0,
        quality: quality.into(),
        title: file_name.into(),
        seeds: 0,
        // GiB, as `parse_size_to_bytes` reads it back.
        size: format!("{:.2} GB", bytes as f64 / 1024f64.powi(3)),
        source: "on disk".into(),
        magnet: String::new(),
        info_hash: String::new(),
        file_index: Some(0),
        partial_pct: None,
        cam: false,
        other_year: None,
        torrent_title: dir_name.into(),
        languages: Vec::new(),
        dub: None,
        dolby_vision_p5: false,
    }
}

fn dolby_vision_without_fallback_in(title: &str, torrent_title: &str) -> bool {
    if !has_dolby_vision_in_title(title) {
        return false;
    }
    let names = format!("{} {}", title, torrent_title).to_lowercase();
    let toks: Vec<&str> = names
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        let profile = match *t {
            "p5" => Some(5),
            "p7" => Some(7),
            "p8" => Some(8),
            "profile" => toks.get(i + 1).and_then(|n| n.parse::<u8>().ok()),
            _ => None,
        };
        if let Some(p) = profile {
            return p == 5;
        }
    }
    !toks
        .iter()
        .any(|t| matches!(*t, "hdr" | "hdr10" | "hdr10p" | "hdr10plus" | "hlg"))
}

fn extract_episode(val: &Value) -> Option<EpisodeRef> {
    if val.is_null() {
        return None;
    }
    Some(EpisodeRef {
        season: val["season_number"].as_u64()? as u32,
        episode: val["episode_number"].as_u64()? as u32,
        name: val["name"].as_str().map(String::from),
        air_date: val["air_date"].as_str().map(String::from),
        unaired: None,
    })
}

/// Apr 28, 2026: Build a full TMDB poster URL from a `poster_path` field.
///
/// TMDB's `/movie/{id}` and `/tv/{id}` endpoints return `poster_path` as a
/// relative segment like `"/qZQqEgXgGRpC8nJa9j5ej31Ynmm.jpg"`; the consumer
/// is expected to prefix it with the image base URL + a size descriptor.
/// We pick `w500` because it's the sweet spot for Cast UI rendering: large
/// enough for the receiver's full-screen poster background on a 1080p TV
/// without paying for unused pixels (`original` is often 2-4 MB; `w500`
/// is ~80-120 KB and indistinguishable at TV viewing distance).
///
/// Defenses:
///   - `None` / empty → `None` (no synthetic URL)
///   - Already-prefixed URL (someone manually built one) → returned as-is
///     so we don't end up with `https://image.tmdb.org/t/p/w500https://...`
///   - Missing leading slash → still works, we insert one
/// Web-remote T-4: strip scene-release noise so the TMDB query is the bare work title. Pure, RED-GREEN tested; boundary-only (never mutates `LibraryEntry.title`, so play/bypass is intact).
pub(crate) fn clean_title_for_tmdb(raw: &str) -> String {
    // Truncate at the FIRST scene "stop token" after normalising `._-`
    // to spaces. Unambiguous markers (SxxExx / Sxx / NxNN / NNNp / WxH)
    // stop anywhere; a 4-digit year and the source/codec/tag keyword set
    // only stop once real title content precedes them, so a title that
    // legitimately opens with such a word ("Web of Lies", "2001 A Space
    // Odyssey") survives. Empty result => caller falls back to raw title.
    fn is_stop(tok: &str, have_content: bool) -> bool {
        let t = tok.to_ascii_lowercase();
        let b = t.as_bytes();
        if b.is_empty() {
            return false;
        }
        // Sxx / SxxExx (S01, S07E19) — unambiguous, stops anywhere.
        if b[0] == b's' && b.len() >= 2 && b[1].is_ascii_digit() {
            return true;
        }
        // NxNN episode (1x06) OR WxH resolution (1920x1038) — unambiguous.
        if let Some(x) = t.find('x') {
            let (l, r) = (&t[..x], &t[x + 1..]);
            if !l.is_empty()
                && !r.is_empty()
                && l.bytes().all(|c| c.is_ascii_digit())
                && r.bytes().all(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
        // Resolution 720p/1080p/2160p — unambiguous.
        if t.len() >= 3 && t.ends_with('p') && t[..t.len() - 1].bytes().all(|c| c.is_ascii_digit())
        {
            return true;
        }
        if !have_content {
            return false;
        }
        // 4-digit release year — only once a title precedes it.
        if t.len() == 4
            && t.bytes().all(|c| c.is_ascii_digit())
            && (t.starts_with("19") || t.starts_with("20"))
        {
            return true;
        }
        matches!(
            t.as_str(),
            "bluray"
                | "blu"
                | "brrip"
                | "bdrip"
                | "dvdrip"
                | "web"
                | "webdl"
                | "webrip"
                | "hdtv"
                | "hdrip"
                | "remux"
                | "x264"
                | "x265"
                | "h264"
                | "h265"
                | "hevc"
                | "xvid"
                | "divx"
                | "aac"
                | "ac3"
                | "dts"
                | "flac"
                | "dd5"
                | "ddp5"
                | "limited"
                | "proper"
                | "rerip"
                | "repack"
                | "unrated"
                | "extended"
                | "remastered"
                | "theatrical"
                | "internal"
                | "3d"
                | "sbs"
                | "hsbs"
                | "mkvonly"
                | "multilang"
                | "multisub"
                | "multilingual"
                | "dubbed"
                | "subbed"
                | "complete"
                | "season"
        )
    }
    let normalized: String = raw
        .chars()
        .map(|c| {
            if c == '.' || c == '_' || c == '-' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut out: Vec<&str> = Vec::new();
    for tok in normalized.split_whitespace() {
        if is_stop(tok, !out.is_empty()) {
            break;
        }
        out.push(tok);
    }
    out.join(" ").trim().to_string()
}

/// Web-remote T-4: normalise a title for similarity comparison — lowercase, every non-alphanumeric run to a single space, trimmed. Pure.
fn title_norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true; // leading-space suppression
    for c in s.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Web-remote T-4: char-level Levenshtein edit distance (unicode-safe; titles are short so O(n*m) is trivial). Pure.
fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Web-remote T-4: orthographic similarity in [0,1] = 1 - lev/maxlen. 1.0 = identical; ~0.93 for a single-char typo in a ~15-char title; garbage scores well under the ACCEPT floor. Pure.
fn title_similarity(a: &str, b: &str) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let (ac, bc): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let max = ac.len().max(bc.len());
    if max == 0 {
        return 0.0;
    }
    1.0 - (levenshtein(&ac, &bc) as f32 / max as f32)
}

/// Web-remote T-4: stopword-filtered asymmetric token containment — fraction of meaningful `query` words that fuzzy-appear (per-word char-sim >= 0.80) among `cand` words. 1.0 = every meaningful query word matched (the canonical title may add more). Stopwords ({the,of,a,an,and,to,in,on,&}) are dropped so common-word coincidence ("the godfather"~"the matrix") doesn't score; if a side is all-stopwords it falls back unfiltered (titles like "It"/"Up"). Right metric for release-cleaned-query vs canonical-title — tolerates typos AND length/subset differences. Pure.
fn title_token_score(query: &str, cand: &str) -> f32 {
    fn toks(s: &str) -> Vec<&str> {
        const STOP: [&str; 9] = ["the", "of", "a", "an", "and", "to", "in", "on", "&"];
        let all: Vec<&str> = s.split_whitespace().collect();
        let kept: Vec<&str> = all.iter().copied().filter(|w| !STOP.contains(w)).collect();
        if kept.is_empty() {
            all
        } else {
            kept
        }
    }
    let q = toks(query);
    if q.is_empty() {
        return 0.0;
    }
    let c = toks(cand);
    let hits = q
        .iter()
        .filter(|qt| c.iter().any(|ct| title_similarity(qt, ct) >= 0.80))
        .count();
    hits as f32 / q.len() as f32
}

/// 2026-06-09: Extract a 4-digit release year (1900-2099) from a TMDB query,
/// returning `(cleaned_query, Some(year))`. Matches both bare (`Spring 2014`)
/// and parenthesised (`Spring (2014)`) forms. The cleaned query has the year
/// token (and any surrounding parens/whitespace) stripped so the API call
/// goes out as the bare title — TMDB's `/search/movie` matches title text,
/// not "title plus year", so leaving the year in the query degrades recall.
/// Returns `(query.to_string(), None)` when no year is present.
///
/// Pure — testable without TMDB.
fn extract_year_from_query(query: &str) -> (String, Option<u32>) {
    // Scan for a 4-digit token whose value is 1900..=2099, allowing
    // surrounding `(` / `)` / whitespace. Use the LAST match (2026-10-04): a
    // release year is written after the title in every form people and the web
    // remote use ("Dune 2021", "Spring (2014)", and the year the remote appends
    // to a row's title), so in "2001 A Space Odyssey 1968" and "Blade Runner 2049
    // 2017" the trailing number is the year and the other one is the title. It
    // was the FIRST match until then, which read those two as films from 2001
    // and 2049.
    let bytes = query.as_bytes();
    let mut last: Option<(String, u32)> = None;
    let mut i = 0;
    while i + 4 <= bytes.len() {
        // Find a digit run of exactly 4
        let is_digit = |b: u8| b.is_ascii_digit();
        let prev_boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'(' | b'[' | b'{' | b'-' | b'.'
            );
        if prev_boundary && (0..4).all(|k| is_digit(bytes[i + k])) {
            let next_boundary = i + 4 == bytes.len()
                || matches!(
                    bytes[i + 4],
                    b' ' | b'\t' | b')' | b']' | b'}' | b'-' | b'.'
                );
            if next_boundary {
                let year_str = &query[i..i + 4];
                if let Ok(year) = year_str.parse::<u32>() {
                    if (1900..=2099).contains(&year) {
                        // Build cleaned query: strip the year, any surrounding
                        // parens, and collapse whitespace.
                        let mut start = i;
                        let mut end = i + 4;
                        // Eat a leading `(` / `[` / `{` if it abuts the year.
                        if start > 0 && matches!(bytes[start - 1], b'(' | b'[' | b'{') {
                            start -= 1;
                        }
                        // Eat a trailing `)` / `]` / `}` if it abuts the year.
                        if end < bytes.len() && matches!(bytes[end], b')' | b']' | b'}') {
                            end += 1;
                        }
                        let cleaned = format!("{} {}", &query[..start], &query[end..]);
                        // Collapse runs of whitespace.
                        let cleaned: String =
                            cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
                        last = Some((cleaned, year));
                    }
                }
            }
        }
        i += 1;
    }
    match last {
        Some((cleaned, year)) => (cleaned, Some(year)),
        None => (query.to_string(), None),
    }
}

/// The ways a query can be read, in the order they are tried: with its trailing
/// year-shaped number as a RELEASE YEAR, and whole, as a title. A query with no
/// such number, or one that is nothing but the number ("1917"), has one reading.
fn query_readings(query: &str) -> Vec<(String, Option<u32>)> {
    let (clean, year) = extract_year_from_query(query);
    let mut readings = Vec::with_capacity(2);
    if year.is_some() && !clean.is_empty() {
        readings.push((clean, year));
    }
    readings.push((query.to_string(), None));
    readings
}

/// Pick the TMDB result for a query, given what each reading of it found.
///
/// 1. A result whose title IS the whole query wins outright: someone who types
///    "Blade Runner 2049" means the film called that, even if a film called
///    "Blade Runner" had come out in 2049.
/// 2. Otherwise the first reading with a confident pick, the year reading first,
///    which is what keeps "Dune 2021" and "Street Fighter 2026" disambiguated.
/// 3. Otherwise the first result of the first reading that found anything, the
///    old behaviour for a query nothing matches confidently.
fn choose_tmdb_match(readings: &[(String, Option<u32>)], found: &[Vec<Value>]) -> Option<Value> {
    let title_of = |c: &Value| -> String {
        title_norm(
            c["title"]
                .as_str()
                .or_else(|| c["name"].as_str())
                .unwrap_or(""),
        )
    };
    if readings.len() > 1 {
        if let (Some((whole, _)), Some(results)) = (readings.last(), found.last()) {
            let want = title_norm(whole);
            if let Some(exact) = results
                .iter()
                .filter(|c| title_of(c) == want)
                .max_by_key(|c| c["vote_count"].as_u64().unwrap_or(0))
            {
                return Some(exact.clone());
            }
        }
    }
    for ((title, year), results) in readings.iter().zip(found) {
        let refs: Vec<&Value> = results.iter().collect();
        if let Some(best) = pick_best_tmdb_candidate(&refs, title, *year) {
            return Some(best);
        }
    }
    found.iter().find_map(|results| results.first().cloned())
}

/// 2026-06-09: Composite score for a TMDB search candidate (movie or tv),
/// in roughly `[0.0, 1.5]`. Combines three orthogonal signals:
///
///   - **title_token_score** (primary, 0.0-1.0): asymmetric token containment
///     against the query. Reuses the same scorer poster lookup uses.
///   - **year_bonus** (+0.20 exact / +0.10 within ±1): when the query carries
///     a year, candidates whose `release_date` / `first_air_date` matches
///     get a strong nudge. The ±1 tolerance covers release-name vs TMDB
///     primary-release-year off-by-ones (common for non-US releases).
///   - **vote_count_bonus** (+0.15 / +0.05 / 0.0): popularity signal that
///     distinguishes "real movie everyone knows" from "obscure same-named
///     short". Floor of 10 votes; logarithmic flattening above 100.
///
/// Pure. The thresholds are conservative: title token-match dominates;
/// the bonuses break ties between same-token-score candidates rather than
/// overriding a title mismatch.
fn score_tmdb_candidate(item: &Value, query_norm: &str, query_year: Option<u32>) -> f32 {
    let title = item["title"]
        .as_str()
        .or_else(|| item["name"].as_str())
        .or_else(|| item["original_title"].as_str())
        .or_else(|| item["original_name"].as_str())
        .unwrap_or("");
    let title_n = title_norm(title);
    let token = title_token_score(query_norm, &title_n);
    // Extra-word penalty. `title_token_score` is query-token COVERAGE, so a superset
    // title fully covers a short query and scores 1.0 ("The Curse" ⊂ "The Curse of Oak
    // Island"; "The Beasts" ⊂ "Transformers: Rise of the Beasts"). Without a length
    // penalty those false-friends win on popularity. Exact-normalized title = no
    // penalty; otherwise scale coverage by query-words / candidate-words. (Folds the
    // guard that used to live only in the /title-meta inline scorer, so ALL title
    // resolution — search + title-meta — shares one strong comparator.)
    let base = if title_n == query_norm {
        1.0
    } else {
        let qw = query_norm.split_whitespace().count().max(1) as f32;
        let cw = title_n.split_whitespace().count().max(1) as f32;
        token * (qw / cw.max(qw))
    };

    let item_year = item["release_date"]
        .as_str()
        .or_else(|| item["first_air_date"].as_str())
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse::<u32>().ok());
    // Year is DECISIVE, not a nudge: for same-title different-year collisions (The
    // Curse 2023 series vs 2022 series vs 1999 movie) an exact-year match must beat a
    // near-year alternate even when the wrong year has far more votes — so exact-year
    // (0.40) > near-year (0.15) + max vote_bonus (0.15). Only applies when the query
    // carries a year (user/rec intent); year-less queries are unaffected.
    let year_bonus = match (query_year, item_year) {
        (Some(q), Some(i)) if q == i => 0.40,
        (Some(q), Some(i)) if (q as i32 - i as i32).abs() <= 1 => 0.15,
        _ => 0.0,
    };

    let votes = item["vote_count"].as_u64().unwrap_or(0);
    let vote_bonus = if votes >= 100 {
        0.15
    } else if votes >= 10 {
        0.05
    } else {
        0.0
    };

    base + year_bonus + vote_bonus
}

/// 2026-06-09: Pick the best TMDB candidate from a slice. Returns `None`
/// when no candidate clears the confidence floor — the caller decides whether
/// to error out or fall back to a less-confident pick.
///
/// Floor logic: a candidate passes if `score >= 0.50` OR it has an exact
/// year-match. The 0.50 floor means at least half the meaningful query
/// tokens are matched; below that, even a popular result is more likely a
/// false friend than the intended title. Exact year-match overrides because
/// queries with year (e.g. `Spring 2014`) are unambiguous user intent.
///
/// Pure.
fn pick_best_tmdb_candidate(
    candidates: &[&Value],
    query: &str,
    query_year: Option<u32>,
) -> Option<Value> {
    let q_norm = title_norm(query);
    let mut best: Option<(f32, &Value)> = None;
    for c in candidates {
        let score = score_tmdb_candidate(c, &q_norm, query_year);
        if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, c));
        }
    }
    let (best_score, best_item) = best?;
    let item_year = best_item["release_date"]
        .as_str()
        .or_else(|| best_item["first_air_date"].as_str())
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse::<u32>().ok());
    let exact_year_match = matches!((query_year, item_year), (Some(q), Some(i)) if q == i);
    if best_score >= 0.50 || exact_year_match {
        Some((*best_item).clone())
    } else {
        None
    }
}

/// What `fresh_details` reads out of a TMDB detail reply.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lookup {
    pub tmdb_id: u64,
    pub title: String,
    /// Release date of a film, first air date of a series (`YYYY-MM-DD`).
    pub date: String,
    /// Films: the first day it could be bought or streamed at home (US digital release).
    pub released_home: Option<String>,
    pub imdb_id: Option<String>,
    pub genres: Vec<String>,
    pub original_language: Option<String>,
    pub overview: Option<String>,
    /// Director or creators, then the first three of the cast.
    pub people: Vec<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
}

fn lookup_from_details(d: &Value, is_tv: bool) -> Option<Lookup> {
    let names = |list: &Value, keep: &dyn Fn(&Value) -> bool, n: usize| -> Vec<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter(|p| keep(p))
            .filter_map(|p| p["name"].as_str().map(String::from))
            .take(n)
            .collect()
    };
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
    let mut people = if is_tv {
        names(&d["created_by"], &|_| true, 2)
    } else {
        names(
            &d["credits"]["crew"],
            &|p| p["job"].as_str() == Some("Director"),
            2,
        )
    };
    people.extend(names(&d["credits"]["cast"], &|_| true, 3));
    let (title_key, date_key) = if is_tv {
        ("name", "first_air_date")
    } else {
        ("title", "release_date")
    };
    // TMDB release type 4 is digital. The earliest one: a re-release years later is not
    // news.
    let released_home = d["release_dates"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|country| country["iso_3166_1"] == "US")
        .flat_map(|country| country["release_dates"].as_array().into_iter().flatten())
        .filter(|r| r["type"] == 4)
        .filter_map(|r| r["release_date"].as_str()?.get(0..10).map(String::from))
        .min();
    Some(Lookup {
        tmdb_id: d["id"].as_u64()?,
        title: text(&d[title_key])?,
        date: text(&d[date_key])?,
        released_home,
        imdb_id: text(&d["external_ids"]["imdb_id"]),
        genres: names(&d["genres"], &|_| true, 8),
        original_language: text(&d["original_language"]),
        overview: text(&d["overview"]),
        people,
        poster_url: tmdb_poster_url(d["poster_path"].as_str()),
        backdrop_url: tmdb_backdrop_url(d["backdrop_path"].as_str()),
    })
}

fn tmdb_poster_url(poster_path: Option<&str>) -> Option<String> {
    let path = poster_path?.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return Some(path.to_string());
    }
    let normalized = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Some(format!("https://image.tmdb.org/t/p/w500{normalized}"))
}

/// TMDB backdrop (16:9 landscape still) at w1280 — for the WIDE home rows (New
/// Episodes / Coming soon), which upscaled a portrait w500 poster ~3-4x under
/// `cover` (fuzzy). A landscape backdrop fills a wide banner near-natively (crisp).
/// Portrait posters stay on the Search grid + Now-view.
fn tmdb_backdrop_url(backdrop_path: Option<&str>) -> Option<String> {
    let path = backdrop_path?.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return Some(path.to_string());
    }
    let normalized = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Some(format!("https://image.tmdb.org/t/p/w1280{normalized}"))
}

fn parse_torrentio_title(title: &str) -> (u32, String, String) {
    let seeds = title
        .find("👤")
        .and_then(|i| title[i..].split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0);
    let size = title
        .find("💾")
        .and_then(|i| {
            let rest = &title[i + "💾".len()..];
            let parts: Vec<&str> = rest.trim().splitn(3, ' ').collect();
            if parts.len() >= 2 {
                Some(format!("{} {}", parts[0], parts[1]))
            } else {
                None
            }
        })
        .unwrap_or_default();
    let source = title
        .find("⚙️")
        .and_then(|i| {
            title[i + "⚙️".len()..]
                .split_whitespace()
                .next()
                .map(String::from)
        })
        .unwrap_or_default();
    (seeds, size, source)
}

fn build_magnet(info_hash: &str, name: &str) -> String {
    let trackers: String = crate::outside::trackers()
        .iter()
        .map(|t| format!("&tr={}", urlencoded(t)))
        .collect();
    format!(
        "magnet:?xt=urn:btih:{}&dn={}{}",
        info_hash,
        urlencoded(name),
        trackers
    )
}

fn urlencoded(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                String::from(b as char)
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

/// Parse inline season/episode markers from a search query string.
///
/// Recognized forms (case-insensitive, ASCII-only):
///   - `S05E06` / `s05e06` / `S5E6` / `s5e6`           (preferred — most common)
///   - `5x06` / `5x6`                                   (alternative slash form)
///   - `season 5 episode 6` / `Season 5 Episode 6`     (verbal)
///   - `season 5` (no episode) / `episode 6` (no season) — captured individually
///
/// Returns `(cleaned_query, season, episode)` where `cleaned_query` is the
/// original query with the marker substring stripped (and adjacent
/// whitespace collapsed). If no marker matches, returns `(query.into(), None, None)`.
///
/// Defenses:
///   - Numeric range clamped to 1..=999 — wider than realistic seasons
///     (max real-world is ~70 e.g. The Simpsons) but tight enough that
///     a 4-digit number isn't accidentally claimed as an episode.
///   - The S/E and `NxN` forms must sit on token boundaries so we don't
///     mangle codec markers like `H.265` / `1080p` / `5.1` audio.
///   - The verbal form requires the literal words `season` or `episode`
///     so a query like `"5 6"` isn't parsed as S5E6.
///
/// Why this exists: see `SearchEngine::search` for the May 6, 2026
/// "endlessly proud about streaming" loop incident — Ruby's tool-loop
/// issued `spela search "The Boys S05E06"` (no flags) and TMDB choked
/// on the marker, returning empty results. Ruby narrated success
/// anyway. Pre-parsing the marker on the engine side makes the
/// natural-language form work first time.
pub(crate) fn parse_episode_markers(query: &str) -> (String, Option<u32>, Option<u32>) {
    use once_cell::sync::Lazy;
    use regex::Regex;

    // Order matters: try most specific patterns first. Each regex
    // returns Some((season, episode)) on first match.
    static RE_SXXEXX: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\b[sS](\d{1,3})[eE](\d{1,3})\b").unwrap());
    static RE_NXM: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b(\d{1,3})x(\d{1,3})\b").unwrap());
    static RE_VERBAL_BOTH: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)\bseason\s+(\d{1,3})\s+(?:and\s+|,\s*)?episode\s+(\d{1,3})\b").unwrap()
    });
    static RE_VERBAL_SEASON_ONLY: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\bseason\s+(\d{1,3})\b").unwrap());
    static RE_VERBAL_EPISODE_ONLY: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\bepisode\s+(\d{1,3})\b").unwrap());

    let parse_clamped = |s: &str| -> Option<u32> {
        let n: u32 = s.parse().ok()?;
        if (1..=999).contains(&n) {
            Some(n)
        } else {
            None
        }
    };

    let strip_match = |q: &str, mat: regex::Match| -> String {
        let mut cleaned = String::with_capacity(q.len());
        cleaned.push_str(&q[..mat.start()]);
        cleaned.push_str(&q[mat.end()..]);
        // Collapse runs of whitespace introduced by the strip.
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    // 1. SxxExx (highest specificity).
    if let Some(caps) = RE_SXXEXX.captures(query) {
        let s = caps.get(1).and_then(|m| parse_clamped(m.as_str()));
        let e = caps.get(2).and_then(|m| parse_clamped(m.as_str()));
        if s.is_some() || e.is_some() {
            let mat = caps.get(0).unwrap();
            return (strip_match(query, mat), s, e);
        }
    }

    // 2. Verbal "season N (and )?episode M" — must come BEFORE NxM so
    //    "season 5 episode 6" isn't accidentally consumed by NxM.
    if let Some(caps) = RE_VERBAL_BOTH.captures(query) {
        let s = caps.get(1).and_then(|m| parse_clamped(m.as_str()));
        let e = caps.get(2).and_then(|m| parse_clamped(m.as_str()));
        if s.is_some() || e.is_some() {
            let mat = caps.get(0).unwrap();
            return (strip_match(query, mat), s, e);
        }
    }

    // 3. NxM — `5x06` / `5x6`. Lower-priority because it can match
    //    things like resolutions in unusual filenames (rare in TMDB
    //    queries but possible).
    if let Some(caps) = RE_NXM.captures(query) {
        let s = caps.get(1).and_then(|m| parse_clamped(m.as_str()));
        let e = caps.get(2).and_then(|m| parse_clamped(m.as_str()));
        if s.is_some() || e.is_some() {
            let mat = caps.get(0).unwrap();
            return (strip_match(query, mat), s, e);
        }
    }

    // 4. Verbal "season N" or "episode M" alone.
    let mut cleaned = query.to_string();
    let mut season_only: Option<u32> = None;
    let mut episode_only: Option<u32> = None;
    if let Some(caps) = RE_VERBAL_SEASON_ONLY.captures(&cleaned) {
        if let Some(s) = caps.get(1).and_then(|m| parse_clamped(m.as_str())) {
            season_only = Some(s);
            let mat = caps.get(0).unwrap();
            cleaned = strip_match(&cleaned, mat);
        }
    }
    if let Some(caps) = RE_VERBAL_EPISODE_ONLY.captures(&cleaned) {
        if let Some(e) = caps.get(1).and_then(|m| parse_clamped(m.as_str())) {
            episode_only = Some(e);
            let mat = caps.get(0).unwrap();
            cleaned = strip_match(&cleaned, mat);
        }
    }
    if season_only.is_some() || episode_only.is_some() {
        return (cleaned, season_only, episode_only);
    }

    (query.to_string(), None, None)
}

fn parse_tv_episode_intent(query: &str) -> (String, TvEpisodeIntent) {
    use once_cell::sync::Lazy;
    use regex::Regex;

    static RE_LATEST_SEASON_FIRST: Lazy<Regex> = Lazy::new(|| {
        Regex::new(
            r"(?i)\b(?:(?:latest|newest)\s+season\s+(?:first|1st)\s+(?:episode|ep)|(?:first|1st)\s+(?:episode|ep)\s+of\s+(?:the\s+)?(?:latest|newest)\s+season)\b",
        )
        .unwrap()
    });
    static RE_LATEST_SEASON: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\b(?:latest|newest)\s+season\b").unwrap());
    static RE_LATEST_EPISODE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\b(?:latest|newest)(?:\s+(?:episode|ep))?\b").unwrap());
    static RE_FIRST_EPISODE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)\b(?:first|1st)\s+(?:episode|ep)\b").unwrap());

    fn strip_match(q: &str, mat: regex::Match) -> String {
        let mut cleaned = String::with_capacity(q.len());
        cleaned.push_str(&q[..mat.start()]);
        cleaned.push_str(&q[mat.end()..]);
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    let patterns = [
        (
            &*RE_LATEST_SEASON_FIRST,
            TvEpisodeIntent::LatestSeasonFirstEpisode,
        ),
        (
            &*RE_LATEST_SEASON,
            TvEpisodeIntent::LatestSeasonFirstEpisode,
        ),
        (&*RE_LATEST_EPISODE, TvEpisodeIntent::LatestEpisode),
        (&*RE_FIRST_EPISODE, TvEpisodeIntent::FirstEpisode),
    ];

    for (re, intent) in patterns {
        if let Some(mat) = re.find(query) {
            return (strip_match(query, mat), intent);
        }
    }

    (query.to_string(), TvEpisodeIntent::None)
}

fn episode_to_search(
    season: Option<u32>,
    episode: Option<u32>,
    intent: TvEpisodeIntent,
    latest_episode: Option<&EpisodeRef>,
) -> (u32, u32) {
    match intent {
        TvEpisodeIntent::LatestEpisode => {
            let latest_season = latest_episode.map(|e| e.season).unwrap_or(1);
            let latest_episode_num = latest_episode.map(|e| e.episode).unwrap_or(1);
            (
                season.unwrap_or(latest_season),
                episode.unwrap_or(latest_episode_num),
            )
        }
        TvEpisodeIntent::LatestSeasonFirstEpisode => {
            let latest_season = latest_episode.map(|e| e.season).unwrap_or(1);
            (season.unwrap_or(latest_season), episode.unwrap_or(1))
        }
        TvEpisodeIntent::FirstEpisode | TvEpisodeIntent::None => match (season, episode) {
            (Some(s), Some(e)) => (s, e),
            (Some(s), None) => (s, 1),
            (None, Some(e)) => (1, e),
            (None, None) => (1, 1),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(season: u32, episode: u32, date: &str) -> TvEp {
        TvEp {
            season,
            episode,
            name: None,
            date: (!date.is_empty()).then(|| date.to_string()),
            airstamp: None,
            explicit_airtime: false,
        }
    }

    #[test]
    fn release_check_cadence_and_cutoff() {
        assert_eq!(
            source_check_interval(SourceCheckMode::Background, 0),
            Some(Duration::from_secs(900))
        );
        for day in [1, 2] {
            assert_eq!(
                source_check_interval(SourceCheckMode::Background, day),
                Some(Duration::from_secs(3600))
            );
        }
        for day in [-1, 3, 90] {
            assert_eq!(
                source_check_interval(SourceCheckMode::Background, day),
                None
            );
        }
        assert_eq!(
            source_check_interval(SourceCheckMode::Home, 3),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            source_check_interval(SourceCheckMode::Search, 0),
            Some(Duration::from_secs(60))
        );
        assert_eq!(release_age("2026-10-31", "2026-11-01"), Some(1));
    }

    #[test]
    fn streaming_placeholder_is_not_a_release_hour_and_sources_decide_home() {
        let mut episode = ep(1, 2, "2026-10-21");
        episode.airstamp = Some("2026-10-21T12:00:00Z".into());
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-21T07:00:00Z")
            .unwrap()
            .timestamp();
        assert!(!episode_is_future(&episode, "2026-10-21", now));
        assert!(episode_is_future(&episode, "2026-10-20", now));
        let episodes = vec![ep(1, 1, "2026-10-14"), episode];
        for status in ["awaiting_sources", "check_failed"] {
            let (last, next) = tvmaze_pick_with_sources(
                &episodes,
                "2026-10-21",
                now,
                &HashMap::from([((1, 2), status)]),
            );
            assert_eq!(last.unwrap().episode, 1);
            assert_eq!(next.unwrap().unaired, Some(false)); // Unknown availability is not unreleased.
        }
        let (last, next) = tvmaze_pick_with_sources(
            &episodes,
            "2026-10-21",
            now,
            &HashMap::from([((1, 2), "available")]),
        );
        assert_eq!(last.unwrap().episode, 2);
        assert!(next.is_none());
        let global =
            json!({"airdate":"2026-10-21", "airtime":"", "airstamp":"2026-10-21T23:30:00Z"});
        assert_eq!(tvmaze_local_date(&global).as_deref(), Some("2026-10-21"));
    }

    #[tokio::test]
    async fn release_checks_reuse_errors_without_turning_them_into_empty_results() {
        let engine = SearchEngine::new(String::new(), String::new());
        let show: ShowInfo =
            serde_json::from_value(json!({"tmdb_id":1,"title":"Example"})).unwrap();
        let entry = EpisodeSources {
            checked: Some(Instant::now()),
            result: Some(Err("provider unavailable".into())),
            ..Default::default()
        };
        engine.episode_sources.lock().unwrap().insert(
            "test:1:2".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(entry)),
        );
        for mode in [
            SourceCheckMode::Home,
            SourceCheckMode::Search,
            SourceCheckMode::Background,
        ] {
            let error = engine
                .episode_sources("test", &show, 1, 2, mode, 0)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "provider unavailable");
        }
    }

    #[tokio::test]
    async fn release_checks_stop_after_discovery_but_search_uses_fresh_result() {
        let engine = SearchEngine::new(String::new(), String::new());
        let show: ShowInfo =
            serde_json::from_value(json!({"tmdb_id":1,"title":"Example"})).unwrap();
        let result = make_result(1, "Example.S01E02.1080p", 10, Some(0));
        let entry = EpisodeSources {
            // Simulate a later explicit search failing after discovery.
            checked: Some(Instant::now()),
            result: Some(Err("offline".into())),
            found: true,
            last_found: vec![result],
        };
        engine.episode_sources.lock().unwrap().insert(
            "test:1:2".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(entry)),
        );
        for mode in [SourceCheckMode::Home, SourceCheckMode::Background] {
            assert_eq!(
                engine
                    .episode_sources("test", &show, 1, 2, mode, 0)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
        assert!(engine
            .episode_sources("test", &show, 1, 2, SourceCheckMode::Search, 0)
            .await
            .is_err());
        // Empty is cached too; it does not trigger another lookup on every render.
        let entry = EpisodeSources {
            checked: Some(Instant::now()),
            result: Some(Ok(vec![])),
            ..Default::default()
        };
        engine.episode_sources.lock().unwrap().insert(
            "test:1:3".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(entry)),
        );
        assert!(engine
            .episode_sources("test", &show, 1, 3, SourceCheckMode::Search, 0)
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn release_instant_keeps_same_day_episode_upcoming_until_drop() {
        let mut scheduled = ep(6, 6, "2026-10-21");
        scheduled.airstamp = Some("2026-10-21T12:00:00+00:00".into());
        scheduled.explicit_airtime = true;
        let drop = chrono::DateTime::parse_from_rfc3339(scheduled.airstamp.as_deref().unwrap())
            .unwrap()
            .timestamp();
        let episodes = vec![ep(6, 5, "2026-10-14"), scheduled.clone()];
        let midnight = chrono::DateTime::parse_from_rfc3339("2026-10-20T22:43:00Z")
            .unwrap()
            .timestamp();
        let (last, next) = tvmaze_pick_at(&episodes, "2026-10-21", midnight);
        assert_eq!(last.unwrap().episode, 5);
        assert_eq!(next.unwrap().unaired, Some(true));
        assert!(episode_is_future(&scheduled, "2026-10-21", drop - 1));
        let (last, next) = tvmaze_pick_at(&episodes, "2026-10-21", drop);
        assert_eq!(last.unwrap().episode, 6);
        assert!(next.is_none());
        scheduled.airstamp = Some("invalid".into());
        assert!(!episode_is_future(&scheduled, "2026-10-21", midnight));
        assert!(episode_is_future(&scheduled, "2026-10-20", midnight));
    }

    #[test]
    fn tvmaze_pick_finds_latest_aired_and_next_upcoming() {
        // Star Trek scenario: E03 aired (Aug 5) but TMDB still says latest=E02.
        // tvmaze_pick must return E03 as latest-aired, E04 as next-upcoming.
        let eps = vec![
            ep(4, 1, "2026-07-16"),
            ep(4, 2, "2026-07-30"),
            ep(4, 3, "2026-08-05"),
            ep(4, 4, "2026-08-13"),
        ];
        let (last, next) = tvmaze_pick(&eps, "2026-08-06");
        assert_eq!(last.map(|r| (r.season, r.episode)), Some((4, 3)));
        assert_eq!(next.map(|r| (r.season, r.episode)), Some((4, 4)));
    }

    #[test]
    fn tvmaze_pick_ignores_undated_and_spans_the_boundary() {
        // Silo scenario: E06 airs Aug 7 (future on Aug 6), E05 aired; an undated
        // episode is skipped, not mistaken for aired.
        let eps = vec![
            ep(3, 5, "2026-07-31"),
            ep(3, 6, "2026-08-07"),
            ep(3, 7, ""), // undated → ignored
        ];
        let (last, next) = tvmaze_pick(&eps, "2026-08-06");
        assert_eq!(last.map(|r| (r.season, r.episode)), Some((3, 5)));
        assert_eq!(next.map(|r| (r.season, r.episode)), Some((3, 6)));
    }

    #[test]
    fn tvmaze_local_date_prefers_airstamp_in_stockholm() {
        // A UTC-noon airstamp → same date in Stockholm (CEST = UTC+2).
        let v = serde_json::json!({"airstamp":"2026-08-07T12:00:00+00:00","airdate":"2026-08-07"});
        assert_eq!(tvmaze_local_date(&v).as_deref(), Some("2026-08-07"));
        // A late-UTC instant rolls into the next Stockholm day.
        let v2 = serde_json::json!({"airstamp":"2026-08-06T23:30:00+00:00","airdate":"2026-08-06","airtime":"23:30"});
        assert_eq!(tvmaze_local_date(&v2).as_deref(), Some("2026-08-07"));
        // No airstamp → fall back to airdate.
        let v3 = serde_json::json!({"airdate":"2026-08-06"});
        assert_eq!(tvmaze_local_date(&v3).as_deref(), Some("2026-08-06"));
    }

    #[test]
    fn is_future_date_guards_unaired_episodes() {
        assert!(
            !is_future_date(""),
            "empty air_date → treat as aired (fail open)"
        );
        assert!(
            !is_future_date("2000-01-01"),
            "long-past date is not future"
        );
        assert!(is_future_date("2099-12-31"), "far-future date is unaired");
        assert!(
            !is_future_date("bad"),
            "unparseable (too short) → not future"
        );
    }

    // ----- Apr 28, 2026: tmdb_poster_url regression suite -----
    //
    // Pin the URL-construction logic so it can't silently regress and start
    // emitting bogus URLs the Default Media Receiver can't fetch. A wrong
    // URL in the LOAD message would land us back in the persistent-overlay
    // fallback (the very bug we're trying to fix).

    #[test]
    fn tmdb_poster_url_typical_path() {
        let url = tmdb_poster_url(Some("/qZQqEgXgGRpC8nJa9j5ej31Ynmm.jpg"));
        assert_eq!(
            url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/qZQqEgXgGRpC8nJa9j5ej31Ynmm.jpg")
        );
    }

    #[test]
    fn tmdb_poster_url_missing_leading_slash_is_inserted() {
        // TMDB always returns leading slash, but defend against a future
        // schema change or upstream bug where it doesn't.
        let url = tmdb_poster_url(Some("abc.jpg"));
        assert_eq!(
            url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
    }

    #[test]
    fn tmdb_poster_url_already_full_url_passes_through() {
        // If someone (mistakenly or via cache migration) has stored a
        // already-prefixed URL, don't double-prefix it.
        let url = tmdb_poster_url(Some("https://example.com/poster.jpg"));
        assert_eq!(url.as_deref(), Some("https://example.com/poster.jpg"));

        let url = tmdb_poster_url(Some("http://example.com/poster.jpg"));
        assert_eq!(url.as_deref(), Some("http://example.com/poster.jpg"));
    }

    #[test]
    fn tmdb_poster_url_none_returns_none() {
        assert_eq!(tmdb_poster_url(None), None);
    }

    // T-4 movie_poster guard paths — deterministic, NO network (both
    // short-circuit before any TMDB call). The TMDB-hit path is
    // integration (network) and intentionally not unit-pinned; the
    // poster-URL shaping it depends on is covered by the
    // `tmdb_poster_url_*` tests above.
    #[tokio::test]
    async fn movie_poster_empty_key_is_none_no_network() {
        let e = SearchEngine::new(String::new(), String::new());
        assert_eq!(e.movie_poster("Blade Runner", Some(1982)).await, None);
    }

    #[tokio::test]
    async fn movie_poster_blank_title_is_none_no_network() {
        let e = SearchEngine::new("dummy-key-never-used".into(), String::new());
        assert_eq!(e.movie_poster("   ", None).await, None);
        assert_eq!(e.movie_poster("", Some(2000)).await, None);
    }

    // T-4 title cleaning — the dominant miss-cause was scene-noise in the
    // parsed title. Pure + deterministic; cases mirror the 2026-05-18
    // production misses (TV-with-SxxExx, untrimmed movie tags).
    #[test]
    fn clean_title_strips_tv_season_episode_noise() {
        assert_eq!(
            clean_title_for_tmdb("Black Mirror S01 720p HDTV x264"),
            "Black Mirror"
        );
        assert_eq!(
            clean_title_for_tmdb("Futurama S07E19 720p HDTV x264-EVOLVE"),
            "Futurama"
        );
        assert_eq!(
            clean_title_for_tmdb("Game Of Thrones S01 S02 S03 Complete 1080p X264 anoXmous"),
            "Game Of Thrones"
        );
    }

    #[test]
    fn clean_title_strips_movie_tags_and_dashes() {
        assert_eq!(
            clean_title_for_tmdb("Enter The Void LIMITED"),
            "Enter The Void"
        );
        assert_eq!(clean_title_for_tmdb("Pacific Rim 3D"), "Pacific Rim");
        assert_eq!(
            clean_title_for_tmdb("The Third Man-720p MP4 AAC x264 BRRip 1949-CC"),
            "The Third Man"
        );
    }

    #[test]
    fn clean_title_preserves_clean_titles_and_leading_year() {
        // No scene tokens → unchanged.
        assert_eq!(clean_title_for_tmdb("Aladdin"), "Aladdin");
        // A title that legitimately OPENS with a year/keyword survives
        // (year/keyword only stop once real content precedes them).
        assert_eq!(
            clean_title_for_tmdb("2001 A Space Odyssey 1080p BluRay"),
            "2001 A Space Odyssey"
        );
    }

    // T-4 typo-tolerance — orthographic similarity gates poster
    // acceptance. Pure, deterministic. Mirrors the real "American Psyco"
    // miss + the latent wrong-poster correctness concern.
    #[test]
    fn title_norm_strips_punct_and_lowercases() {
        assert_eq!(title_norm("American Psyco!!"), "american psyco");
        assert_eq!(title_norm("The.Third_Man  (1949)"), "the third man 1949");
        assert_eq!(title_norm("  Spirited—Away  "), "spirited away");
    }

    #[test]
    fn title_similarity_recovers_typo_rejects_garbage() {
        // Identical → 1.0 (the >= STRONG 0.90 fast-path).
        assert!((title_similarity("american psycho", "american psycho") - 1.0).abs() < 1e-6);
        // One-char typo in a ~15-char title → well above ACCEPT (0.72),
        // below STRONG (so it ranks rather than early-outs).
        let s = title_similarity("american psyco", "american psycho");
        assert!(s > 0.85 && s < 1.0, "typo sim was {s}");
        // Coincidental wrong film → far below ACCEPT → titled fallback,
        // never a confidently-wrong poster.
        assert!(
            title_similarity("american psyco", "the godfather") < 0.5,
            "garbage must score < ACCEPT"
        );
    }

    #[test]
    fn levenshtein_basic() {
        let c = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(levenshtein(&c("abc"), &c("abc")), 0);
        assert_eq!(levenshtein(&c("abc"), &c("axc")), 1);
        assert_eq!(levenshtein(&c("psyco"), &c("psycho")), 1);
        assert_eq!(levenshtein(&c(""), &c("abc")), 3);
    }

    // T-4 token containment — the metric the poster gate actually uses.
    // Pins the three behaviours: typo recovery, SUBSET acceptance (the
    // 2026-05-18 51->47 regression: whole-string Levenshtein wrongly
    // rejected legit length differences), garbage rejection.
    #[test]
    fn title_token_score_typo_subset_and_garbage() {
        // Typo: both query words fuzzy-match → full containment.
        assert!(
            (title_token_score("american psyco", "american psycho") - 1.0).abs() < 1e-6,
            "typo must reach STRONG (1.0)"
        );
        // Subset: release-cleaned query ⊂ canonical title → 1.0 (the
        // regression this fixes — every query word appears).
        assert!(
            (title_token_score(
                "lord of the rings fellowship",
                "the lord of the rings the fellowship of the ring"
            ) - 1.0)
                .abs()
                < 1e-6,
            "query-subset-of-canonical must be full containment"
        );
        // True garbage → 0.0 (no meaningful word overlaps) → below the
        // hair-above-zero ACCEPT → titled fallback, never a wrong poster.
        assert_eq!(title_token_score("american psyco", "the godfather"), 0.0);
        // Stopword anti-coincidence: a shared "the" must NOT score —
        // otherwise the low ACCEPT would accept "The Matrix" for "The
        // Godfather". Meaningful words (godfather vs matrix) don't match.
        assert_eq!(title_token_score("the godfather", "the matrix"), 0.0);
        assert_eq!(title_token_score("", "anything"), 0.0);
    }

    #[test]
    fn tmdb_poster_url_empty_returns_none() {
        assert_eq!(tmdb_poster_url(Some("")), None);
        assert_eq!(
            tmdb_poster_url(Some("   ")),
            None,
            "Whitespace-only path must be rejected."
        );
    }

    #[test]
    fn tmdb_poster_url_handles_special_chars_in_path() {
        // TMDB poster paths are alphanumeric + dot, but defend against
        // unusual filenames (different image bucket, different content type).
        let url = tmdb_poster_url(Some("/some-name_with.dots-and_underscores.png"));
        assert_eq!(
            url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/some-name_with.dots-and_underscores.png")
        );
    }

    #[test]
    fn a_recorded_series_reply_gives_what_the_fresh_list_needs() {
        let d: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/tmdb/slow_horses_tv_details.json"
        ))
        .unwrap();
        let l = lookup_from_details(&d, true).unwrap();
        assert_eq!((l.tmdb_id, l.title.as_str()), (95480, "Slow Horses"));
        assert_eq!(l.date, "2022-04-01");
        assert!(l.imdb_id.as_deref().unwrap().starts_with("tt"));
        assert!(l.people.contains(&"Gary Oldman".to_string()));
        assert!(l.genres.contains(&"Crime".to_string()));
        assert!(
            lookup_from_details(&d, false).is_none(),
            "a series reply is not a film"
        );
    }

    #[test]
    fn a_recorded_film_reply_gives_its_first_day_at_home() {
        let d: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/fresh/tmdb_movie_details.json"
        ))
        .unwrap();
        let l = lookup_from_details(&d, false).unwrap();
        assert_eq!((l.title.as_str(), l.date.as_str()), ("Fjord", "2026-06-13"));
        assert_eq!(l.released_home.as_deref(), Some("2026-11-24"));
        assert!(l.people.contains(&"Cristian Mungiu".to_string()));
    }

    #[test]
    fn tmdb_poster_url_picks_w500_size() {
        // Pin the size choice so a future "let's use original" tweak that
        // bloats Cast LOAD messages by 20× gets caught by tests.
        let url = tmdb_poster_url(Some("/x.jpg")).unwrap();
        assert!(
            url.contains("/w500/"),
            "URL must include the w500 size descriptor: {url}"
        );
        assert!(
            !url.contains("/original/"),
            "Original-size posters are 2-4 MB, too heavy for the LOAD msg"
        );
    }

    #[test]
    fn tmdb_poster_url_show_info_serde_roundtrip() {
        // Apr 28, 2026: Adding a new optional field to ShowInfo shouldn't
        // break deserialization of pre-Apr-28 cached last_search.json files.
        // Pin the back-compat property here so a #[serde(default)] regression
        // is immediately visible.
        let legacy_json = r#"{
            "tmdb_id": 12345,
            "title": "Hijack"
        }"#;
        let info: ShowInfo =
            serde_json::from_str(legacy_json).expect("legacy ShowInfo must deserialize");
        assert_eq!(info.title, "Hijack");
        assert!(
            info.poster_url.is_none(),
            "Missing poster_url field in old JSON must default to None."
        );
    }

    #[test]
    fn test_is_hevc_from_title() {
        assert!(is_hevc_from_title("Movie.2025.1080p.BluRay.x265-GROUP.mkv"));
        assert!(is_hevc_from_title("Movie.HEVC.1080p.mkv"));
        assert!(is_hevc_from_title("Movie.H265.mkv"));
        assert!(is_hevc_from_title("Movie.H.265.mkv"));
        assert!(is_hevc_from_title("Movie.10Bit.DDP5.1.mkv"));
        assert!(is_hevc_from_title("Movie.10-bit.mkv"));
        assert!(!is_hevc_from_title(
            "Movie.2025.1080p.BluRay.x264-GROUP.mkv"
        ));
        assert!(!is_hevc_from_title("Movie.H264.AAC.mp4"));
        assert!(!is_hevc_from_title("Movie.mp4"));
    }

    #[test]
    fn test_is_hevc_from_title_space_separated_variants() {
        // Apr 15, 2026 regression guard: `playWEB` and other release groups
        // format codec names with literal spaces. Real example from the
        // Apr 15 incident: "The Boys S05E02 Teenage Kix 2160p AMZN WEB-DL
        // DDP5 1 Atmos H 265-playWEB.mkv" was ranked #1 above a 1080p
        // H.264 release because the old codec detector missed "H 265".
        assert!(
            is_hevc_from_title(
                "The Boys S05E02 Teenage Kix 2160p AMZN WEB-DL DDP5 1 Atmos H 265-playWEB.mkv"
            ),
            "space-separated 'H 265' must register as HEVC"
        );
        assert!(is_hevc_from_title("Movie H 265 playWEB.mkv"));
        assert!(is_hevc_from_title("Movie H-265 playWEB.mkv"));
        assert!(is_hevc_from_title("Movie h 265.mkv"));
        // H 264 variants must NOT register as HEVC.
        assert!(
            !is_hevc_from_title(
                "The Boys S05E02 Teenage Kix 1080p AMZN WEB-DL DDP5 1 Atmos H 264-playWEB.mkv"
            ),
            "space-separated 'H 264' must NOT register as HEVC"
        );
        assert!(!is_hevc_from_title("Movie H 264 playWEB.mkv"));
        assert!(!is_hevc_from_title("Movie h 264.mkv"));
    }

    /// HDR10 is NOT Dolby Vision, and the difference decides whether a 4K release
    /// is reachable at all: tier 2 hard-gates DV (the GTX 1650 cannot parse its
    /// RPU, and VLC renders profile 5 with wrong colour), while plain HDR decodes
    /// fine everywhere. Real 2160p release name from the Star City S01E08 search.
    #[test]
    fn test_plain_hdr_is_not_gated_as_dolby_vision() {
        assert!(!has_dolby_vision_in_title(
            "Star.City.S01E08.HDR.2160p.WEB.h265.HeBits-GRACE"
        ));
        assert!(!has_dolby_vision_in_title("Movie.2160p.HDR10.WEB.x265"));
        assert!(has_dolby_vision_in_title("Movie.2160p.DV.HDR.HEVC.mkv"));
    }

    /// 2026-11-07: profile 5 (DV with no HDR picture underneath) is told from the
    /// hybrid kind by name. Every name here is a real release: the VisionQuest one
    /// was ffprobed as profile 5 on the server, the rest come from the recorded
    /// Torrentio lists in tests/fixtures/torrentio/.
    #[test]
    fn test_dolby_vision_without_fallback_reads_the_name() {
        let p5 = |title: &str| dolby_vision_without_fallback(&make_result(1, title, 10, Some(0)));
        // Measured profile 5, compatibility id 0.
        assert!(p5(
            "VisionQuest S01E02 Theseus 2160p DSNP WEB-DL DDP5 1 Atmos DV H 265-RAWR"
        ));
        // Hybrids name an HDR picture beside DV.
        assert!(!p5(
            "East of Eden 2026 S01E05 Departure 2160p NF WEB-DL DDP5 1 Atmos DV HDR H 265-FLUX.mkv"
        ));
        assert!(!p5(
            "Blade Runner 2049 2017 UHD BluRay 1080p DD Atmos 5 1 DoVi HDR10 x265-SM737"
        ));
        assert!(!p5(
            "Project Hail Mary 2026 1080p BluRay DoVi HDR10P TrueHD Atmos 7 1 x265-GeneM"
        ));
        // An explicit profile decides, whatever else is named.
        assert!(!p5("Проект «Конец света» / Project Hail Mary (2026) UHD BDRemux | 2160p | 4K | HDR10+ | Dolby Vision P7 | D | MovieDalen | IMAX"));
        assert!(!p5("Проект «Конец света» / Project Hail Mary (2026) WEB-DL-HEVC 2160p | 4K | HDR10+ | Dolby Vision Profile 8 | D P L A | IMAX"));
        // Not Dolby Vision at all.
        assert!(!p5("Star.City.S01E08.HDR.2160p.WEB.h265.HeBits-GRACE"));
        // The torrent's own title counts too: a pack that names HDR10 is a hybrid.
        let mut r = make_result(1, "Silo.S03E01.WEB-DL.2160p.DV.mkv", 10, Some(0));
        r.torrent_title =
            "Укрытие / Silo / Сезон: 3 [2026 HDR10 HDR10+ Dolby Vision WEB-DL 2160p 4k]".into();
        assert!(!dolby_vision_without_fallback(&r));
    }

    /// 2026-11-07: a copy on disk is judged by the ranker's own class against the
    /// chosen release. Real names: the Babylon Berlin pair is from the recorded list
    /// (a Russian dub and the German original), the telesync and the BluRay are from
    /// the Project Hail Mary list.
    #[test]
    fn test_on_disk_copy_worse_on_uses_the_rankers_class() {
        let original = make_result(1, "Babylon.Berlin.S05E01.1080p.ARD.WEB-DL.mp4", 17, Some(0));
        let dub = make_result(
            2,
            "Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv",
            17,
            Some(0),
        );
        let set = vec![original.clone(), dub.clone()];
        // A dub is also tagged for another language, so it is worse on both.
        assert_eq!(
            on_disk_copy_worse_on(&set, &original, &dub, opts_for(false, "de")),
            vec!["dub", "language"]
        );
        assert!(
            on_disk_copy_worse_on(&set, &dub, &original, opts_for(false, "de")).is_empty(),
            "the original may stand in for a dub chosen by hand"
        );

        let bluray = make_result(
            3,
            "Project Hail Mary 2026 1080p BluRay DoVi HDR10P TrueHD Atmos 7 1 x265-GeneM",
            39,
            Some(0),
        );
        let cam = make_result(
            4,
            "Project.Hail.Mary.2026.1080p.TELESYNC.HC.x264-SyncUP",
            271,
            Some(0),
        );
        let set = vec![bluray.clone(), cam.clone()];
        for transcoding in [false, true] {
            let worse = on_disk_copy_worse_on(&set, &bluray, &cam, opts_for(transcoding, "en"));
            assert!(
                worse.contains(&"cam copy"),
                "transcoding={transcoding}: {worse:?}"
            );
        }
        assert!(on_disk_copy_worse_on(&set, &bluray, &bluray, opts_for(false, "en")).is_empty());
    }

    /// 2026-11-09: a release the BYTES proved profile 5 (`dolby_vision_p5` set by the
    /// server from a probe of the served file) ranks below a non-DV 1080p for VLC
    /// however hybrid its NAME looks. Names and sizes from the live S01E06 list.
    #[test]
    fn test_vlc_demotes_a_byte_proved_profile_5_whatever_its_name_says() {
        let mut p5 = make_result(
            1,
            "VisionQuest.S01E06.Stallo.ITA.ENG.2160p.DSNP.WEB-DL.DDP5.1.DV.HDR.H.265-MeM.GP.mkv",
            40,
            Some(0),
        );
        p5.quality = "2160p".into();
        p5.size = "6.48 GB".into();
        p5.dolby_vision_p5 = true;
        let mut hd = make_result(
            2,
            "VisionQuest S01E06 Deadlock 1080p DSNP WEB-DL DDP5 1 Atmos H 264-RAWR[EZTVx.to].mkv",
            2690,
            Some(0),
        );
        hd.size = "2.28 GB".into();
        // Unmarked, the same name is a hybrid and the 4K leads (the 2026-11-07 rule).
        let mut unmarked = p5.clone();
        unmarked.dolby_vision_p5 = false;
        let mut results = vec![unmarked, hd.clone()];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert_eq!(results[0].title, p5.title, "by its name it is a hybrid");
        assert!(!results[0].dolby_vision_p5);
        // Marked by the bytes, it ranks behind the 1080p and keeps its mark.
        let mut results = vec![p5.clone(), hd.clone()];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert_eq!(results[0].title, hd.title, "the bytes outrank the name");
        assert!(results[1].dolby_vision_p5, "the mark survives ranking");
    }

    /// The ruling itself (2026-11-07): for VLC, a profile 5 4K ranks below a 1080p
    /// without DV, while a hybrid 4K still beats it, as since 2026-09-05.
    #[test]
    fn test_vlc_demotes_dolby_vision_profile_5_but_not_hybrids() {
        let mut p5 = make_result(
            1,
            "VisionQuest S01E02 Theseus 2160p DSNP WEB-DL DDP5 1 Atmos DV H 265-RAWR",
            40,
            Some(0),
        );
        p5.quality = "2160p".into();
        p5.size = "9.8 GB".into();
        let mut hd = make_result(2, "VisionQuest.S01E02.1080p.WEB.h264-ETHEL", 40, Some(0));
        hd.size = "3.1 GB".into();
        let mut results = vec![p5.clone(), hd.clone()];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        // The ranker renumbers ids after sorting, so the titles are compared.
        assert_eq!(
            results[0].title, hd.title,
            "profile 5 must not lead for VLC"
        );
        assert!(
            results[1].dolby_vision_p5,
            "the demoted row carries its mark"
        );
        assert!(!results[0].dolby_vision_p5);

        let mut hybrid = make_result(
            3,
            "East of Eden 2026 S01E05 Departure 2160p NF WEB-DL DDP5 1 Atmos DV HDR H 265-FLUX.mkv",
            40,
            Some(0),
        );
        hybrid.quality = "2160p".into();
        hybrid.size = "9.8 GB".into();
        let mut results = vec![hd, hybrid.clone()];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert_eq!(
            results[0].title, hybrid.title,
            "a hybrid 4K still wins for VLC"
        );
        assert!(!results[0].dolby_vision_p5);
    }

    #[test]
    fn test_has_dolby_vision_in_title() {
        // Real problematic filename from the failed Boys S05E01 play
        assert!(has_dolby_vision_in_title(
            "The Boys S05E01 Fifteen Inches of Sheer Dynamite 2160p AMZN WEB-DL DDP5 1 Atmos DV HDR H 265-FLUX"
        ));
        // Common DV markers in various punctuation styles
        assert!(has_dolby_vision_in_title("Movie.2160p.DV.HDR.HEVC.mkv"));
        assert!(has_dolby_vision_in_title("Movie.2160p.DV.P7.HEVC.mkv"));
        assert!(has_dolby_vision_in_title("Movie.DoVi.HDR.HEVC.mkv"));
        assert!(has_dolby_vision_in_title("Movie.Dolby.Vision.HDR.mkv"));
        assert!(has_dolby_vision_in_title("Movie Dolby Vision HDR.mkv"));
        // Word-boundary check — DVD and DVDRip must NOT match
        assert!(!has_dolby_vision_in_title("Movie.2025.DVD.x264.mkv"));
        assert!(!has_dolby_vision_in_title("Movie.2025.DVDRip.x264.mkv"));
        assert!(!has_dolby_vision_in_title("Movie.2025.DVD9.x264.mkv"));
        // No DV markers at all
        assert!(!has_dolby_vision_in_title(
            "Movie.2025.1080p.BluRay.x264.mkv"
        ));
        assert!(!has_dolby_vision_in_title(
            "Movie.2025.2160p.HEVC.HDR10.mkv"
        ));
    }

    #[test]
    fn test_parse_torrentio_title() {
        // Actual torrentio format uses emoji + space-separated fields
        let title = "Movie.mkv\n👤 42 💾 1.5 GB ⚙️ TorrentGalaxy";
        let (seeds, size, source) = parse_torrentio_title(title);
        assert_eq!(seeds, 42);
        assert_eq!(size, "1.5 GB");
        assert_eq!(source, "TorrentGalaxy");
    }

    #[test]
    fn test_parse_torrentio_title_missing_fields() {
        let (seeds, size, source) = parse_torrentio_title("No metadata here");
        assert_eq!(seeds, 0);
        assert_eq!(size, "");
        assert_eq!(source, "");
    }

    #[test]
    fn test_urlencoded() {
        assert_eq!(urlencoded("hello world"), "hello%20world");
        assert_eq!(urlencoded("foo/bar"), "foo%2Fbar");
        assert_eq!(urlencoded("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn test_build_magnet() {
        let magnet = build_magnet("abc123", "Movie.mkv");
        assert!(magnet.starts_with("magnet:?xt=urn:btih:abc123&dn=Movie.mkv"));
        assert!(magnet.contains("&tr="));
    }

    fn make_result(id: usize, title: &str, seeds: u32, file_index: Option<u32>) -> TorrentResult {
        TorrentResult {
            id,
            quality: "1080p".into(),
            title: title.into(),
            seeds,
            size: "1 GB".into(),
            source: "Test".into(),
            magnet: "magnet:test".into(),
            info_hash: "test".into(),
            file_index,
            partial_pct: None,
            cam: false,
            other_year: None,
            torrent_title: String::new(),
            languages: Vec::new(),
            dub: None,
            dolby_vision_p5: false,
        }
    }

    /// 2026-09-05 anchor. Release names copied VERBATIM out of the live
    /// `last_search.json` for the Star City S01E06 play that reached the screen
    /// with six French subtitle tracks and no English one. Seeds are the real
    /// ones Torrentio reported that evening.
    #[test]
    fn test_ranking_star_city_s01e06_prefers_the_english_release() {
        let mut results = vec![
            make_result(
                1,
                "Star.City.S01E06.PL.Ai.1080p.ATVP.WEB-DL.DDPA5.1.H.264-XuploaD.mkv",
                903,
                None,
            ),
            make_result(
                2,
                "Star City S01E06 MULTI 1080p WEB H264-HiggsBoson.mkv",
                174,
                None,
            ),
            make_result(
                3,
                "Star.City.S01E06.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                166,
                None,
            ),
        ];
        rank_results_mut_prefer(&mut results, true, Some("en"));
        assert!(
            results[0].title.contains("MeGusta"),
            "the plain English release must win over a Polish AI-dub (903 seeds) \
             and a French MULTI (174 seeds); got {:?}",
            results[0].title
        );
        assert!(
            results[1].title.contains("MULTI"),
            "MULTI keeps English audio, so it outranks the full Polish dub; got {:?}",
            results[1].title
        );
        assert!(results[2].title.contains("PL.Ai"));
    }

    #[test]
    fn test_language_fit_bucket_clean_english_release() {
        // Real names from the same search + the previously-working episodes.
        for title in [
            "Star.City.S01E06.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
            "Star.City.S01E06.Awl.in.a.Sack.1080p.WEBRip.10Bit.DDP5.1.x265-NeoNoir.mkv",
            "The Boys S05E02 Teenage Kix 1080p AMZN WEB-DL DDP5 1 Atmos H 264-playWEB.mkv",
        ] {
            assert_eq!(
                language_fit_bucket(title, Some("en")),
                0,
                "clean English release misclassified: {title}"
            );
        }
    }

    #[test]
    fn test_language_fit_bucket_foreign_and_multi() {
        assert_eq!(
            language_fit_bucket(
                "Star.City.S01E06.PL.Ai.1080p.ATVP.WEB-DL.DDPA5.1.H.264-XuploaD.mkv",
                Some("en")
            ),
            2,
            "a Polish dub of an English show is a foreign release"
        );
        assert_eq!(
            language_fit_bucket(
                "Star City S01E06 MULTI 1080p WEB H264-HiggsBoson.mkv",
                Some("en")
            ),
            1,
            "MULTI is multi-market packaging, not a full dub"
        );
        // Dual-language: the show's OWN language is tagged alongside the foreign
        // one (`ENG.Atmos` beside `ITA`), so the original audio is DOCUMENTED as
        // present. That makes it clean, not a compromise — the audio picker takes
        // English by `original_language`, and the English subtitle comes from
        // OpenSubtitles regardless of what the file ships. Demoting these was
        // costing real bitrate for nothing.
        assert_eq!(
            language_fit_bucket(
                "Star.City.S01E06.Awl.in.a.Sack.1080p.ATVP.WEB-DL.DDP5.1.ENG.Atmos.ITA.H265-TheBlackKing.mkv",
                Some("en")
            ),
            0
        );
    }

    /// `WEB-DL` splits to `WEB` + `DL`, and German scene releases use `DL` for
    /// "Dual Language" — including it in the marker table would demote nearly
    /// every web release ever made. This test is the guard on that omission.
    #[test]
    fn test_language_fit_bucket_web_dl_is_not_a_language_marker() {
        assert_eq!(
            language_fit_bucket(
                "Star.City.S01E06.Awl.in.a.Sack.1080p.ATVP.WEB-DL.DDP5.1.Atmos.H265-Group.mkv",
                Some("en")
            ),
            0
        );
        // Substring traps: PL inside SAMPLE, IT inside WITH, ITA inside CAPITAL.
        assert_eq!(
            language_fit_bucket(
                "Sample.Movie.With.Capital.Letters.1080p.x264.mkv",
                Some("en")
            ),
            0
        );
    }

    /// A marker naming the show's OWN language is the RIGHT release, never a
    /// demotion: a `FRENCH` tag on a French-original film means the original.
    #[test]
    fn test_language_fit_bucket_respects_non_english_originals() {
        assert_eq!(
            language_fit_bucket(
                "Anatomie.d.une.chute.2023.FRENCH.1080p.BluRay.x264.mkv",
                Some("fr")
            ),
            0
        );
        // …and the English dub of that same French film IS the mismatch.
        assert_eq!(
            language_fit_bucket(
                "Anatomy.of.a.Fall.2023.ENGLISH.1080p.BluRay.x264.mkv",
                Some("fr")
            ),
            2
        );
    }

    /// Torrentio's list for Babylon Berlin S05E01, recorded from the live API on
    /// 2026-10-06: all 5 streams, hashes removed. The series is German (TMDB
    /// `original_language: de`).
    const F_TORRENTIO_BABYLON_BERLIN_S05E01: &str =
        include_str!("../tests/fixtures/torrentio/babylon_berlin_s05e01.json");

    /// A recorded Torrentio list through the parser the live search uses.
    fn recorded(fixture: &str) -> Vec<TorrentResult> {
        let resp: Value = serde_json::from_str(fixture).unwrap();
        torrent_results_from_streams(&resp)
    }
    fn opts_for(transcoding: bool, original_language: &str) -> RankOpts<'_> {
        RankOpts {
            transcoding,
            original_language: Some(original_language),
            pref: QualityPref::Auto,
            runtime_min: None,
        }
    }

    /// 2026-10-06 anchor. Play on Babylon Berlin S05E01 opened a Russian release:
    /// `...1080p.Ru.Ultradox.mkv` (1.48 GB) led `...1080p.ARD.WEB-DL.mp4` (909 MB),
    /// the German broadcaster's own copy, at 17 seeds each.
    #[test]
    fn test_a_russian_dub_does_not_lead_a_german_series() {
        for transcoding in [false, true] {
            let r = ranked(
                recorded(F_TORRENTIO_BABYLON_BERLIN_S05E01),
                opts_for(transcoding, "de"),
            );
            assert!(
                r[0].title.contains("ARD.WEB-DL"),
                "transcoding={transcoding}: the German release leads; got{}",
                top(&r, 5)
            );
        }
    }

    /// Torrentio's lists for Pachinko S01E02, Tenet and Shōgun S01E01, recorded
    /// from the live API on 2026-12-04, hashes removed. The spoken languages
    /// beside them are TMDB's for each title, read the same day.
    const F_TORRENTIO_PACHINKO_S01E02: &str =
        include_str!("../tests/fixtures/torrentio/pachinko_s01e02.json");
    const F_TORRENTIO_TENET: &str = include_str!("../tests/fixtures/torrentio/tenet_2020.json");
    const F_TORRENTIO_SHOGUN_S01E01: &str =
        include_str!("../tests/fixtures/torrentio/shogun_s01e01.json");

    fn spoken(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|c| c.to_string()).collect()
    }
    /// How many releases of a list name each language, for failure messages.
    fn named_counts(results: &[TorrentResult]) -> String {
        let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
        for r in results {
            for l in audio_languages_named(r) {
                *counts.entry(l).or_default() += 1;
            }
        }
        format!("{} releases, named: {counts:?}", results.len())
    }

    /// 2026-12-04 anchor. TMDB calls Pachinko English; its releases say Korean,
    /// and Korean is among the languages TMDB lists as spoken in it. The Korean
    /// releases are the original audio, Apple's own mix, and must neither be
    /// marked as dubs nor sink below thin English-labelled sources.
    #[test]
    fn test_a_multilingual_series_takes_its_audio_language_from_the_releases() {
        let results =
            filter_results_by_show_title(recorded(F_TORRENTIO_PACHINKO_S01E02), "Pachinko");
        let lang = original_audio_language(Some("en"), &spoken(&["ko", "ja", "en"]), &results);
        assert_eq!(lang.as_deref(), Some("ko"), "{}", named_counts(&results));

        let r = ranked(results, opts_for(false, "ko"));
        let korean_dubs: Vec<&str> = r
            .iter()
            .filter(|x| x.dub.as_ref().is_some_and(|d| d.iter().any(|l| l == "KO")))
            .map(|x| x.title.as_str())
            .collect();
        assert!(
            korean_dubs.is_empty(),
            "Korean marked as a dub: {korean_dubs:?}"
        );
        // The Rutracker copy carries a Russian dub AND the Korean original.
        let ru_ko = r
            .iter()
            .find(|x| x.title.contains("Chapter.Two.HDR.2160p.WEB-DL.H265"))
            .expect("the Rutracker 2160p copy is in the list");
        assert!(ru_ko.dub.is_none(), "{:?}", ru_ko.dub);
        // A Spanish copy with only Spanish named is still a dub.
        assert!(
            r.iter()
                .filter(|x| x.title.contains("Castellano"))
                .all(|x| x.dub.is_some()),
            "{}",
            top(&r, 40)
        );
        assert!(!r[0].plays_only_by_hand(), "{}", top(&r, 5));
    }

    /// The guard's two other halves, on lists where a dub language floods the
    /// releases. Tenet: Russian and Ukrainian are spoken in the film, and a
    /// Russian dub tracker lists many copies, but nowhere near half. Shōgun: half
    /// its releases name Russian, which is not spoken in it at all.
    #[test]
    fn test_a_dub_language_never_becomes_the_original_audio() {
        let tenet = recorded(F_TORRENTIO_TENET);
        assert_eq!(
            original_audio_language(Some("en"), &spoken(&["en", "et", "ru", "uk"]), &tenet),
            None,
            "{}",
            named_counts(&tenet)
        );
        let shogun = filter_results_by_show_title(recorded(F_TORRENTIO_SHOGUN_S01E01), "Shogun");
        assert_eq!(
            original_audio_language(Some("en"), &spoken(&["en", "ja"]), &shogun),
            None,
            "{}",
            named_counts(&shogun)
        );
        // Too few releases decide nothing, however they lean.
        let pachinko = recorded(F_TORRENTIO_PACHINKO_S01E02);
        let korean: Vec<TorrentResult> = pachinko
            .into_iter()
            .filter(|x| audio_languages_named(x).iter().any(|l| l == "ko"))
            .take(MIN_RELEASES_FOR_AUDIO_LANGUAGE - 1)
            .collect();
        assert_eq!(korean.len(), MIN_RELEASES_FOR_AUDIO_LANGUAGE - 1);
        assert_eq!(
            original_audio_language(Some("en"), &spoken(&["ko", "en"]), &korean),
            None
        );
        // No TMDB language, no judgement.
        assert_eq!(
            original_audio_language(None, &spoken(&["ko"]), &tenet),
            None
        );
    }

    /// TMDB's two language fields, read the way the search reads them.
    #[test]
    fn test_tmdb_spoken_languages_reads_both_fields() {
        let tv = json!({"spoken_languages":[{"iso_639_1":"ko"},{"iso_639_1":"ja"},{"iso_639_1":"en"}],
                        "languages":["ko","ja","en"]});
        assert_eq!(tmdb_spoken_languages(&tv), ["ko", "ja", "en"]);
        let film = json!({"spoken_languages":[{"iso_639_1":"EN"},{"iso_639_1":""}]});
        assert_eq!(tmdb_spoken_languages(&film), ["en"]);
        assert!(tmdb_spoken_languages(&json!({})).is_empty());
    }

    const F_TORRENTIO_SILO_S03E01: &str =
        include_str!("../tests/fixtures/torrentio/silo_s03e01.json");
    const F_TORRENTIO_THE_PROMISED_LAND: &str =
        include_str!("../tests/fixtures/torrentio/the_promised_land_2023.json");

    /// Counted by eye on the recorded lists, release by release. Silo: six Polish
    /// AI dubs, four Russian, one Czech, one French. The Promised Land: four from
    /// a Russian tracker, one Italian, one Spanish; the 67 GB UHD remux among them
    /// very likely carries the Danish track too, and is marked on its Russian flag
    /// alone (see `language_fit_of`).
    const SILO_DUBS: usize = 12;
    const PROMISED_LAND_DUBS: usize = 6;

    /// Torrentio's own words about a release's languages, on real titles: the
    /// last line, which spela used to parse for seeds and size and then drop.
    #[test]
    fn test_torrentio_language_line_is_read() {
        let (title, languages) = parse_torrentio_languages(
            "Babylon.Berlin.S05.1080p.Ru.Ultradox\nBabylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv\n👤 17 💾 1.48 GB ⚙️ EXT\n🇷🇺",
        );
        assert_eq!(
            title,
            "Babylon.Berlin.S05.1080p.Ru.Ultradox Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv"
        );
        assert_eq!(languages, ["ru"]);
        // No language line at all: the German broadcaster's own copy.
        let (_, none) = parse_torrentio_languages(
            "Babylon.Berlin.S05.1080p.ARD.WEB-DL\nBabylon.Berlin.S05E01.1080p.ARD.WEB-DL.mp4\n👤 17 💾 909.14 MB ⚙️ EXT",
        );
        assert!(none.is_empty(), "{none:?}");
        // The four labels Torrentio prints beside the flags.
        let languages_of = |t: &str| parse_torrentio_languages(t).1;
        assert_eq!(
            languages_of("Kleo S01 DUBBED WEBRip x265-ION265\nKleo.S01E01.DUBBED.WEBRip.x265-ION265[eztv.re].mp4\n👤 2 💾 360.56 MB ⚙️ EZTV\nDubbed"),
            ["dubbed"]
        );
        assert_eq!(
            languages_of("Silo.S03E01.2026.WEB-DL.1080p-Dual-Lat\n👤 5 💾 2.19 GB ⚙️ Cinecalidad\nDual Audio / 🇲🇽"),
            ["dual-audio", "es"],
            "a Mexican flag is Spanish"
        );
        assert_eq!(
            languages_of("[moon] La casa de papel - Money Heist Season 1 1080p WEBRip x264 AC3 DualAudio MultiSubs\nE01 Episode 1.mp4\n👤 5 💾 1.3 GB ⚙️ 1337x\nMulti Subs / Dual Audio / 🇪🇸"),
            ["multi-subs", "dual-audio", "es"]
        );
        // A web release's subtitle list: 26 flags, English first.
        let many = languages_of(
            "Silo S03E01 1080p WEB h264-ETHEL EZTV\n👤 2271 💾 3.91 GB ⚙️ EZTV\n🇬🇧 / 🇯🇵 / 🇷🇺 / 🇮🇹 / 🇵🇹 / 🇪🇸 / 🇰🇷 / 🇨🇳 / 🇫🇷 / 🇩🇪 / 🇳🇱 / 🇮🇳 / 🇵🇱 / 🇨🇿 / 🇭🇺 / 🇧🇬 / 🇺🇦 / 🇩🇰 / 🇸🇪 / 🇳🇴 / 🇹🇷 / 🇸🇦 / 🇮🇱 / 🇮🇩 / 🇲🇾 / 🇹🇭",
        );
        assert_eq!((many.len(), many[0].as_str()), (26, "en"), "{many:?}");
        // Seeds, size and source still come off the same title.
        assert_eq!(
            parse_torrentio_title(
                "Babylon.Berlin.S05.1080p.Ru.Ultradox\nBabylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv\n👤 17 💾 1.48 GB ⚙️ EXT\n🇷🇺"
            ),
            (17, "1.48 GB".to_string(), "EXT".to_string())
        );
    }

    /// What is a dub and what is not, on releases copied from 14 live Torrentio
    /// lists (2026-10-06): the file name, Torrentio's whole title for it, and the
    /// title's original language from TMDB.
    #[test]
    fn test_a_dub_is_told_from_subtitles_and_from_a_named_original() {
        let cases: [(&str, &str, &str, Option<&[&str]>, u32); 26] = [
            // the anchor: a two-letter tag and a Russian flag
            (
                "Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv",
                "Babylon.Berlin.S05.1080p.Ru.Ultradox\nBabylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv\n👤 17 💾 1.48 GB ⚙️ EXT\n🇷🇺",
                "de",
                Some(&["RU"]),
                2,
            ),
            // named twice over
            (
                "Babylon.Berlin.s05e01.HD1080p.WEBRip.Rus.RuDub.tv.mkv",
                "Babylon.Berlin.s05.HD1080p.WEBRip.Rus\nBabylon.Berlin.s05e01.HD1080p.WEBRip.Rus.RuDub.tv.mkv\n👤 4 💾 2.15 GB ⚙️ EXT\n🇷🇺",
                "de",
                Some(&["RU"]),
                2,
            ),
            // says DUBBED and names no language
            (
                "Kleo.S01E01.DUBBED.WEBRip.x265-ION265[eztv.re].mp4",
                "Kleo S01 DUBBED WEBRip x265-ION265\nKleo.S01E01.DUBBED.WEBRip.x265-ION265[eztv.re].mp4\n👤 2 💾 360.56 MB ⚙️ EZTV\nDubbed",
                "de",
                Some(&[]),
                2,
            ),
            // an English dub of a Korean series
            (
                "Squid.Game.S01E01.DUBBED.720p.NF.WEBRip.x264-GalaxyTV.mkv",
                "Squid.Game.S01.COMPLETE.DUBBED.720p.NF.WEBRip.x264-GalaxyTV\nSquid.Game.S01E01.DUBBED.720p.NF.WEBRip.x264-GalaxyTV.mkv\n👤 31 💾 431.14 MB ⚙️ ThePirateBay\nDubbed",
                "ko",
                Some(&[]),
                2,
            ),
            // two dubs and no German
            (
                "Dark.1x01.Segreti.ITA.ENG.1080p.WEBMux.DD5.1.x264-Morpheus.mkv",
                "Dark.1x01.Segreti.ITA.ENG.1080p.WEBMux.DD5.1.x264-Morpheus.mkv\n👤 5 💾 1.38 GB ⚙️ 1337x\n🇬🇧 / 🇮🇹",
                "de",
                Some(&["EN", "IT"]),
                2,
            ),
            // the Polish AI dub of an English series
            (
                "Silo.S03E01.PL.Ai.1080p.ATVP.WEB-DL.DDPA5.1.H.264-XuploaD.mkv",
                "Silo.Sezon03.PL.Ai.1080p.ATVP.WEB-DL.DDPA5.1.H.264-XuploaD\nSilo.S03E01.PL.Ai.1080p.ATVP.WEB-DL.DDPA5.1.H.264-XuploaD.mkv\n👤 146 💾 3.86 GB ⚙️ BestTorrents\n🇵🇱",
                "en",
                Some(&["PL"]),
                2,
            ),
            // a Russian studio dub
            (
                "Silo.S03E01.1080p.rus.LostFilm.TV.mkv",
                "Silo.S03E01.1080p.rus\n👤 26 💾 2.84 GB ⚙️ EXT\n🇷🇺",
                "en",
                Some(&["RU"]),
                2,
            ),
            // a French dub
            (
                "Slow.Horses.S05E01.FRENCH.WEBRip.x264.mp4",
                "Slow.Horses.S05E01.FRENCH.WEBRip.x264.mp4\n👤 9 💾 338.48 MB ⚙️ Torrent9\n🇫🇷",
                "en",
                Some(&["FR"]),
                2,
            ),
            // English audio on a Norwegian film; the Italian is a subtitle
            (
                "The ugly stepsister (2025) ENG Ac3 5.1 sub Ita WEBDL 720p H264 [ArMor] iDN_CreW.mkv",
                "The ugly stepsister (2025) ENG Ac3 5.1 sub Ita WEBDL 720p H264 [ArMor] iDN_CreW\n👤 81 💾 2.62 GB ⚙️ 1337x\n🇬🇧 / 🇮🇹",
                "no",
                Some(&["EN"]),
                2,
            ),
            // a Russian flag and nothing else: marked, knowingly
            (
                "Bastarden.2023.1080p.BluRay.x264-SbR_EniaHD.mkv",
                "Меч короля / Bastarden / The Promised Land (2023) BDRip 1080p от EniaHD | D | Пифагор\n👤 5 💾 13.89 GB ⚙️ Rutor\n🇷🇺",
                "da",
                Some(&["RU"]),
                2,
            ),
            // Hindi and English, no Spanish
            (
                "Money.Heist.S01E01.1080p.NF.WEB-DL.HIN-ENG.DD+5.1.x264-Telly.mkv",
                "Money Heist S01 1080p NF WEB-DL Hindi - English DD 5.1 x264 - Telly\nMoney.Heist.S01E01.1080p.NF.WEB-DL.HIN-ENG.DD+5.1.x264-Telly.mkv\n👤 3 💾 1.76 GB ⚙️ 1337x\n🇬🇧 / 🇮🇳",
                "es",
                Some(&["EN", "HI"]),
                2,
            ),
            // German audio with French subtitles is not a dub
            (
                "Babylon.Berlin.S05e01.Fansub.Vostfr.Web.H264.mp4",
                "Babylon.Berlin.S05e01.Fansub.Vostfr.Web.H264\n👤 51 💾 308.79 MB ⚙️ Torrent9\n🇫🇷",
                "de",
                None,
                2,
            ),
            // English audio; the Polish flag is the pack's subtitles
            (
                "Silo.S03E01.HDR.2160p.WEB.h265-ETHEL.mkv",
                "Silo (2026) (S03 Complete) 2160p.ATVP.WEB- DL.DDP5.1.Atmos.DV.HDR.H.265-FLUX-ETHEL / Napisy PL\nSilo.S03E01.HDR.2160p.WEB.h265-ETHEL.mkv\n👤 8 💾 8.92 GB ⚙️ BestTorrents\n🇵🇱",
                "en",
                None,
                2,
            ),
            // Spanish audio with Swedish subtitles
            (
                "La.Casa.De.Papel.S01E01.mkv",
                "La.Casa.De.Papel.(Money.Heist).S01.SweSub.1080p.x264-Justiso\nLa.Casa.De.Papel.S01E01.mkv\n👤 11 💾 779.3 MB ⚙️ ThePirateBay\n🇸🇪",
                "es",
                None,
                2,
            ),
            // subtitled, not dubbed
            (
                "Silo.S03E01.VOSTFR.WEB.H264-SUPPLY.mp4",
                "Silo.S03E01.VOSTFR.WEB.H264-SUPPLY\n👤 57 💾 302.34 MB ⚙️ Torrent9\n🇫🇷",
                "en",
                None,
                2,
            ),
            // two audio tracks: the dub plus the original
            (
                "Silo.S03E01.2026.WEB-DL.1080p-Dual-Lat.mkv",
                "Silo.S03E01.2026.WEB-DL.1080p-Dual-Lat\n👤 5 💾 2.19 GB ⚙️ Cinecalidad\nDual Audio / 🇲🇽",
                "en",
                None,
                2,
            ),
            // DAN names the Danish original
            (
                "La.Terra.Promessa.2023.iTA-DAN.Bluray.1080p.x264-CYBER.mkv",
                "La.Terra.Promessa.2023.iTA-DAN.Bluray.1080p.x264-CYBER.mkv\n👤 3 💾 11.04 GB ⚙️ 1337x\n🇮🇹",
                "da",
                None,
                0,
            ),
            // KOR names the Korean original
            (
                "No.Other.Choice.2025.1080p.AMZN.WEB-DL.DDP5.1.ITA.KOR.Atmos.H264-TheBlackKing.mkv",
                "No.Other.Choice.2025.1080p.AMZN.WEB-DL.DDP5.1.ITA.KOR.Atmos.H264-TheBlackKing\n👤 17 💾 10.77 GB ⚙️ 1337x\n🇮🇹 / 🇰🇷",
                "ko",
                None,
                0,
            ),
            // GER names the German original
            (
                "Dark.S01E01.Secrets.DUAL-AUDIO.GER-ENG.1080p.10bit.WEBRip.6CH.x265.HEVC-PSA.mkv",
                "Dark.S01.COMPLETE.DUAL-AUDIO.GER-ENG.1080p.10bit.WEBRip.6CH.x265\nDark.S01E01.Secrets.DUAL-AUDIO.GER-ENG.1080p.10bit.WEBRip.6CH.x265.HEVC-PSA.mkv\n👤 383 💾 715.1 MB ⚙️ ThePirateBay\nDual Audio / 🇬🇧 / 🇩🇪",
                "de",
                None,
                1,
            ),
            // SPA names the Spanish original
            (
                "La.casa.de.papel.S01E01.SPA-ENG.1080p.10bit.WEBRip.2CH.x265.HEVC-PSA.mkv",
                "La Casa de Papel / Money Heist 2017 Complete Seasons 1 to 5 1080p 10bit WEBRip 2CH x265 HEVC-PSA\nLa.casa.de.papel.S01.SPA-ENG.1080p.10bit.WEBRip.2CH.x265.HEVC-PSA/La.casa.de.papel.S01E01.SPA-ENG.1080p.10bit.WEBRip.2CH.x265.HEVC-PSA.mkv\n👤 6 💾 626.89 MB ⚙️ TorrentGalaxy\n🇬🇧 / 🇪🇸",
                "es",
                None,
                0,
            ),
            // `Chi` is an Italian word here, not Chinese
            (
                "Silo.3x01.Chi.Sei.Tu.ITA.ENG.1080p.ATVP.WEBRip.AAC.x265-Pir8.mkv",
                "Silo - S03 (2026) [COMPLETE] 1080p ATVP Rip x265 ita eng AAC Sub ita eng[Pir8]\nSilo.3x01.Chi.Sei.Tu.ITA.ENG.1080p.ATVP.WEBRip.AAC.x265-Pir8.mkv\n👤 336 💾 698.3 MB ⚙️ ThePirateBay\n🇬🇧 / 🇮🇹 / 🇨🇳",
                "en",
                None,
                0,
            ),
            // `iT` is the iTunes source tag, not Italian
            (
                "No Other Choice 2025 1080p iT WEB-DL AAC2 0 H 264-NTb.mkv",
                "No Other Choice 2025 1080p iT WEB-DL AAC2 0 H 264-NTb\n👤 73 💾 6.56 GB ⚙️ ThePirateBay",
                "ko",
                None,
                0,
            ),
            // English SUBTITLES, and Torrentio flags the Korean
            (
                "No.Other.Choice.2025.1080p.ENG.SUB.SCREENER.WEB-DL.H265.AAC-AOC.mkv",
                "No.Other.Choice.2025.1080p.ENG.SUB.SCREENER.WEB-DL.H265.AAC-AOC\n👤 175 💾 6.9 GB ⚙️ 1337x\n🇬🇧 / 🇰🇷",
                "ko",
                None,
                0,
            ),
            // English subtitles on a French film
            (
                "Amelie 2001 English subs BluRay Rip",
                "Amelie 2001 English subs BluRay Rip\n👤 24 💾 696.01 MB ⚙️ ThePirateBay",
                "fr",
                None,
                2,
            ),
            // a 26-flag subtitle list that includes English
            (
                "Silo.S03E01.1080p.WEB.h264-ETHEL[EZTVx.to].mkv",
                "Silo S03E01 1080p WEB h264-ETHEL EZTV\n👤 2271 💾 3.91 GB ⚙️ EZTV\n🇬🇧 / 🇯🇵 / 🇷🇺 / 🇮🇹 / 🇵🇹 / 🇪🇸 / 🇰🇷 / 🇨🇳 / 🇫🇷 / 🇩🇪 / 🇳🇱 / 🇮🇳 / 🇵🇱 / 🇨🇿 / 🇭🇺 / 🇧🇬 / 🇺🇦 / 🇩🇰 / 🇸🇪 / 🇳🇴 / 🇹🇷 / 🇸🇦 / 🇮🇱 / 🇮🇩 / 🇲🇾 / 🇹🇭",
                "en",
                None,
                0,
            ),
            // the Italian original
            (
                "M.Il.Figlio.Del.Secolo.S01e01.Ita.1080p.h265.10bit.SubS-Me7alh.mkv",
                "M Il Figlio del Secolo S01e01-08 [1080p Ita h265 10bit SubS] byMe7alh [MIRCrew]\nM.Il.Figlio.Del.Secolo.S01e01.Ita.1080p.h265.10bit.SubS-Me7alh.mkv\n👤 52 💾 999.19 MB ⚙️ ilCorSaRoNeRo\n🇮🇹",
                "it",
                None,
                0,
            ),
        ];
        for (file, torrentio, original, dub, bucket) in cases {
            let (torrent_title, languages) = parse_torrentio_languages(torrentio);
            let fit = language_fit_of(file, &torrent_title, &languages, Some(original));
            let want = dub.map(|d| d.iter().map(|l| l.to_string()).collect::<Vec<_>>());
            assert_eq!(fit.dub, want, "dub, for a {original} title: {file}");
            assert_eq!(
                fit.bucket, bucket,
                "language tier, for a {original} title: {file}"
            );
            // Without the title's language nothing is called a dub: it would be a guess.
            assert_eq!(
                language_fit_of(file, &torrent_title, &languages, None).dub,
                None,
                "{file}"
            );
        }
    }

    /// The whole Babylon Berlin list: what is marked, and where it lands.
    #[test]
    fn test_dubs_are_marked_ranked_last_and_play_only_by_hand() {
        let r = ranked(
            recorded(F_TORRENTIO_BABYLON_BERLIN_S05E01),
            opts_for(false, "de"),
        );
        let titles: Vec<&str> = r.iter().map(|x| x.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Babylon.Berlin.S05E01.1080p.ARD.WEB-DL.mp4",
                "Babylon.Berlin.S05e01.Fansub.Vostfr.Web.H264.mp4",
                "Babylon.Berlin.s05e01.HD1080p.WEBRip.Rus.RuDub.tv.mkv",
                "Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv",
                "Babylon.Berlin.S05E01.400p.Ru.Ultradox.avi",
            ],
            "the German copies first, whatever their resolution; then the dubs"
        );
        for (i, x) in r.iter().enumerate() {
            let dub = i >= 2;
            assert_eq!(x.dub.is_some(), dub, "{}", x.title);
            assert_eq!(x.plays_only_by_hand(), dub, "{}", x.title);
            if dub {
                assert_eq!(x.dub.as_deref(), Some(&["RU".to_string()][..]));
            }
        }
        // The mark survives the trip to the remote and back (`last_search.json`).
        let wire = serde_json::to_value(&r[2]).unwrap();
        assert_eq!(wire["dub"], serde_json::json!(["RU"]));
        assert!(serde_json::to_value(&r[0]).unwrap().get("dub").is_none());
        let back: TorrentResult = serde_json::from_value(wire).unwrap();
        assert!(back.plays_only_by_hand());
    }

    /// An English series, where nearly everything watched here lives: 133 real
    /// releases for Silo S03E01. The dubs are marked, and nothing that names
    /// English is.
    #[test]
    fn test_an_english_series_marks_its_dubs_and_nothing_that_names_english() {
        for transcoding in [true, false] {
            let r = ranked(
                filter_results_by_show_title(recorded(F_TORRENTIO_SILO_S03E01), "Silo"),
                opts_for(transcoding, "en"),
            );
            let dubs: Vec<String> = r
                .iter()
                .filter(|x| x.dub.is_some())
                .map(|x| format!("{:?} {}", x.dub.as_ref().unwrap(), x.title))
                .collect();
            assert_eq!(dubs.len(), SILO_DUBS, "marked:\n{}", dubs.join("\n"));
            assert!(r[0].dub.is_none(), "a dub leads:{}", top(&r, 3));
            for x in &r {
                let names_english = x.languages.iter().any(|l| l == "en")
                    || release_tokens(&x.title)
                        .iter()
                        .any(|t| t == "ENG" || t == "ENGLISH");
                assert!(
                    !(names_english && x.dub.is_some()),
                    "names English and is marked a dub: {}",
                    x.title
                );
            }
            // Among releases spela can address, no dub sits above a real source.
            let addressable: Vec<&TorrentResult> =
                r.iter().filter(|x| x.file_index.is_some()).collect();
            let first_dub = addressable.iter().position(|x| x.dub.is_some()).unwrap();
            assert!(
                addressable[first_dub..]
                    .iter()
                    .all(|x| x.plays_only_by_hand() || has_dolby_vision_in_title(&x.title)),
                "transcoding={transcoding}: a real source ranks below a dub"
            );
        }
    }

    /// A Danish film. `iTA-DAN` names the original beside the dub, so that
    /// release stays a real source; the releases that only carry a foreign flag
    /// are marked.
    #[test]
    fn test_a_danish_film_keeps_the_releases_that_name_danish() {
        let r = ranked(
            recorded(F_TORRENTIO_THE_PROMISED_LAND),
            opts_for(false, "da"),
        );
        let kept = r
            .iter()
            .find(|x| x.title.contains("iTA-DAN"))
            .expect("the Italian+Danish release is in the list");
        assert!(kept.dub.is_none(), "{}", kept.title);
        let dubs: Vec<&str> = r
            .iter()
            .filter(|x| x.dub.is_some())
            .map(|x| x.title.as_str())
            .collect();
        assert_eq!(dubs.len(), PROMISED_LAND_DUBS, "marked: {dubs:#?}");
        assert!(r[0].dub.is_none(), "a dub leads:{}", top(&r, 3));
    }

    /// The language tier must not strand him on a dead swarm. It carries no seed
    /// term of its own — `effective_res_tier` runs first and demotes the 3-seed
    /// clean release below the well-seeded MULTI, so the guard is structural.
    #[test]
    fn test_language_still_outranks_a_better_seeded_multi() {
        // SUPERSEDED 2026-09-06. This asserted that a 3-seed clean release loses to
        // a 400-seed MULTI, which held only because the seed-viability bar demoted
        // the clean one. With the bar gone, language decides as it should: a
        // release whose subtitles are all in the wrong language is unwatchable,
        // which is a different kind of problem from one that downloads slowly, and
        // only the second of those is something the stall gate can rescue.
        let mut results = vec![
            make_result(1, "Show.S01E01.1080p.WEB.x264-Clean.mkv", 3, Some(0)),
            make_result(
                2,
                "Show S01E01 MULTI 1080p WEB H264-Group.mkv",
                400,
                Some(0),
            ),
        ];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert!(
            !results[0].title.contains("MULTI"),
            "language outranks seeds; got {:?}",
            results[0].title
        );
    }

    /// 2026-09-13 anchor, Terminator 3. Titles, seed counts and size strings
    /// copied VERBATIM from the live `/search` response; `file_index` is the
    /// real `fileIdx` Torrentio returned for each.
    ///
    /// The disc image won on every quality tier — biggest file, so the fattest
    /// bitrate by `size_tier`, and 1080p like the rest — and spela could not
    /// address a file inside it, so playing it fetched menus and extras while
    /// the 31 GB feature stayed at zero bytes.
    #[test]
    fn test_unaddressable_disc_image_ranks_below_every_addressable_release() {
        let mut results = vec![
            make_full(
                1,
                "Terminator.3.Rise.of.the.Machines.2003.1080p.CEE.BluRay.AVC.TrueHD.5.1-FGT",
                10,
                "35.47 GB",
                None,
            ),
            make_full(
                2,
                "Terminator.3.Rise.of.the.Machines.2003.BluRay.1080p.TrueHD.5.1.AVC.REMUX-FraMeSToR.mkv",
                47,
                "22.2 GB",
                Some(0),
            ),
            make_full(
                3,
                "Terminator 3 Rise of the Machines 2003 1080p AMZN CORE WEB-DL DDP 5 1 H 264-PiRaTeS.mkv",
                21,
                "7.5 GB",
                Some(0),
            ),
        ];
        rank_results_mut_prefer(&mut results, false, Some("en"));

        assert_eq!(
            results.last().unwrap().title,
            "Terminator.3.Rise.of.the.Machines.2003.1080p.CEE.BluRay.AVC.TrueHD.5.1-FGT",
            "the release with no fileIdx must sink to the bottom"
        );
        // Demoted, NOT dropped — the seed-bar argument: an exclusion is
        // invisible and permanent, and a title where every release lacks a
        // fileIdx would otherwise return nothing at all.
        assert_eq!(results.len(), 3, "demoted, never removed");
        // A 22.2 GB single-file REMUX carries fileIdx 0 and is untouched. This
        // is the assertion that proves tier 0 is about ADDRESSABILITY and not a
        // size rule wearing a different name.
        assert!(results[0].title.contains("REMUX-FraMeSToR"));
    }

    /// Tier 0 must be silent between two releases that both carry a fileIdx —
    /// otherwise it would be reordering on a property it does not distinguish.
    #[test]
    fn test_addressability_does_not_reorder_two_addressable_releases() {
        let a = make_full(1, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 40, "4 GB", Some(0));
        let b = make_full(2, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 40, "4 GB", Some(7));
        let ctx = RankCtx::for_set(
            &[],
            RankOpts {
                transcoding: false,
                original_language: Some("en"),
                pref: QualityPref::Auto,
                runtime_min: None,
            },
        );
        assert_eq!(rank_cmp(&a, &b, &ctx), std::cmp::Ordering::Equal);
    }

    fn make_full(
        id: usize,
        title: &str,
        seeds: u32,
        size: &str,
        file_index: Option<u32>,
    ) -> TorrentResult {
        let mut r = make_sized(id, title, seeds, size);
        r.file_index = file_index;
        r
    }

    #[test]
    fn only_the_same_picture_is_an_equal_release() {
        let pick = make_sized(1, "Film.2024.2160p.WEB-DL.HEVC.mkv", 30, "10 GB");
        let equal =
            |title: &str, size: &str| is_an_equal_release(&make_sized(2, title, 30, size), &pick);
        assert!(equal("Film.2024.2160p.WEB.x265-GRP.mkv", "8 GB"));
        assert!(equal("Film.2024.2160p.WEB.x265-GRP.mkv", "14 GB"));
        assert!(
            !equal("Film.2024.2160p.WEB.x265-GRP.mkv", "5.6 GB"),
            "starved"
        );
        assert!(
            !equal("Film.2024.2160p.REMUX.HEVC.mkv", "40 GB"),
            "four times the bytes to wait for"
        );
        assert!(
            !equal("Film.2024.1080p.WEB.x265-GRP.mkv", "10 GB"),
            "fewer pixels"
        );
        assert!(
            !equal("Film.2024.WEB.x265-GRP.mkv", "10 GB"),
            "resolution unknown"
        );
        assert!(
            !equal("Film.2024.2160p.WEB.x265-GRP.mkv", "?"),
            "size unknown"
        );
        let mut other_film = make_sized(3, "Film.2024.2160p.WEB.x265-GRP.mkv", 90, "10 GB");
        other_film.other_year = Some(1998);
        assert!(
            !is_an_equal_release(&other_film, &pick),
            "plays only by hand"
        );
    }

    fn make_sized(id: usize, title: &str, seeds: u32, size: &str) -> TorrentResult {
        let mut r = make_result(id, title, seeds, Some(0));
        r.size = size.into();
        r
    }

    /// The full Star City S01E08 candidate list, copied VERBATIM from the live
    /// server on 2026-09-05 (titles, seed counts and size strings all real).
    ///
    /// The first version of this fixture was NOT verbatim, and it cost a wrong
    /// test: two titles were reconstructed from a 62-character truncated
    /// terminal display, which silently dropped the `ITA` marker from
    /// `...ENG.Atmos.ITA.H265-TheBlackKing` and invented a group name. The test
    /// then asserted that release should rank first, the live server correctly
    /// ranked it fifth, and the live server was briefly accused of being wrong.
    /// Copy the string out of the artifact, never out of your own rendering.
    /// Ranked for the 4K monitor, this is the case that motivated the bitrate
    /// tier: the 1.00 GB x265 at roughly 2.1 Mbps was winning on seeds alone and
    /// read as visibly compressed at close viewing distance.
    fn star_city_s01e08_live_candidates() -> Vec<TorrentResult> {
        vec![
            make_sized(
                1,
                "Star.City.S01E08.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                274,
                "1001.27 MB",
            ),
            make_sized(
                2,
                "Star City (2026) - S01E08 - The Wolves (1080p ATV WEB-DL x265 Silence)",
                103,
                "2.33 GB",
            ),
            make_sized(
                3,
                "Star.City.S01E08.The.Wolves.1080p.WEBRip.10Bit.DDP5.1.x265-NeoNoir.mkv",
                91,
                "1.3 GB",
            ),
            make_sized(
                4,
                "Star.City.S01E08.720p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                76,
                "602.24 MB",
            ),
            make_sized(
                5,
                "Star.City.S01E08.480p.x264-mSD[EZTVx.to].mkv",
                58,
                "488.45 MB",
            ),
            make_sized(
                7,
                "Star.City.S01E08.The.Wolves.1080p.ATVP.WEB-DL.DDP5.1.ENG.Atmos.ITA.H265-TheBlackKing.mkv",
                47,
                "2.78 GB",
            ),
            make_sized(
                8,
                "Star.City.S01E08.I.lupi.ITA.ENG.1080p.ATVP.WEB-DL.DD5.1.H.264-MeM.GP.mkv",
                21,
                "5.09 GB",
            ),
            make_sized(
                12,
                "Star.City.S01E08.HDR.2160p.WEB.h265.HeBits-GRACE",
                1,
                "11.28 GB",
            ),
        ]
    }

    /// The bitrate has to back the pixels. A release does not become sharp by
    /// carrying "2160p" in its name, and a starved 4K spreading too few bits over
    /// four times the pixels looks WORSE than a fat 1080p — which is the whole
    /// reason this test exists rather than a plain resolution preference.
    ///
    /// Sizes are the real Star City S01E08 ones plus one hypothetical thin 4K.
    #[test]
    fn test_a_starved_4k_loses_to_a_fat_1080p() {
        let fat_1080p = make_sized(
            1,
            "Star.City.S01E08.1080p.WEB-DL.H.264-NTb.mkv",
            200,
            "5.09 GB",
        );
        let thin_4k = make_sized(2, "Star.City.S01E08.2160p.WEB.h265-Group", 200, "4 GB");
        let real_4k = make_sized(3, "Star.City.S01E08.2160p.WEB.h265-Group", 200, "11.85 GB");

        // Yardstick: the best 1080p in the set.
        let bpp = best_1080p_bytes_per_pixel(&[fat_1080p.clone(), thin_4k.clone()], None);
        assert!(bpp.is_some());

        // The thin 4K carries less data per pixel than the 1080p it would
        // displace, so it ranks BELOW it.
        assert!(is_starved_4k(&thin_4k, bpp));
        assert!(
            effective_res_tier(&thin_4k, false, bpp) > effective_res_tier(&fat_1080p, false, bpp)
        );

        // The real 24 Mbps 4K is not starved and still wins.
        assert!(!is_starved_4k(&real_4k, bpp));
        assert!(
            effective_res_tier(&real_4k, false, bpp) < effective_res_tier(&fat_1080p, false, bpp)
        );

        // End to end through the ranker, both 4Ks present at once.
        let mut results = vec![fat_1080p, thin_4k, real_4k];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert!(
            results[0].size.contains("11.85"),
            "got {:?}",
            results[0].size
        );
        assert!(
            results[1].size.contains("5.09"),
            "got {:?}",
            results[1].size
        );
        assert!(
            results[2].size.contains("4 GB"),
            "got {:?}",
            results[2].size
        );
    }

    #[test]
    fn test_ranking_prefers_the_fatter_encode_on_the_4k_monitor() {
        let mut results = star_city_s01e08_live_candidates();
        rank_results_mut_prefer(&mut results, false, Some("en")); // vlc — native decode

        // AMENDED 2026-09-06 when the seed-viability bar was removed. The 11.28 GB
        // 2160p leads now: at 0.55 of the best 1080p's bytes-per-pixel it clears
        // the starvation floor, and its ONE seed no longer demotes it — whether
        // one seed can deliver is measured downstream, not predicted here.
        assert!(
            results[0].title.contains("2160p"),
            "the un-starved 4K leads; got {:?}",
            results[0].title
        );
        // The original point of this test stands underneath it: the fattest
        // usable 1080p is the 5.09 GB dual-language WEB-DL at 21 seeds, ahead of
        // the 274-seed 1.00 GB rip. `ITA.ENG` documents the original audio as
        // present, so the release is clean and the audio picker takes English by
        // `original_language`.
        let top_1080p = results
            .iter()
            .find(|r| r.title.contains("1080p"))
            .expect("a 1080p in the list");
        assert!(
            top_1080p.title.contains("I.lupi"),
            "expected the 5.09 GB dual-language WEB-DL; got {:?}",
            top_1080p.title
        );
        // Order below it is by SIZE, not by seeds, which is the whole point: the
        // 274-seed 1.00 GB used to be first and now sits behind every fatter
        // encode of the same episode.
        let pos = |needle: &str| {
            results
                .iter()
                .position(|r| r.title.contains(needle))
                .unwrap()
        };
        assert!(
            pos("TheBlackKing") < pos("Silence"),
            "2.78 GB before 2.33 GB"
        );
        assert!(pos("Silence") < pos("NeoNoir"), "2.33 GB before 1.3 GB");
        assert!(
            pos("NeoNoir") < pos("MeGusta[EZTVx.to].mkv"),
            "1.3 GB before 1.00 GB"
        );
    }

    /// The 48-seed 2160p for this episode is `file_index: 7` — one episode inside
    /// a season pack — and while the pack penalty was tier 1 that put it at
    /// position 16, behind a 1.00 GB rip. All three well-seeded 4Ks for this
    /// episode are pack files; the only standalone one has a single seed.
    ///
    /// Record copied verbatim from the live server, 2026-09-05.
    #[test]
    fn test_a_4k_inside_a_season_pack_wins_on_the_monitor() {
        let mut results = star_city_s01e08_live_candidates();
        results.push({
            let mut r = make_sized(
                16,
                "Star.City.S01E08.2160p.ATVP.WEB-DL.DV.HDR.H.265.RGzsRutracker.mkv",
                48,
                "11.85 GB",
            );
            r.file_index = Some(7);
            r
        });
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert!(
            results[0].title.contains("2160p"),
            "the pack penalty must no longer outrank resolution; got {:?}",
            results[0].title
        );
        // Pack membership is not a tiebreak either: two releases identical on
        // everything else rank equally whether or not one sits inside a pack.
        let mut pair = vec![
            {
                let mut r = make_sized(1, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 100, "3 GB");
                r.file_index = Some(4);
                r
            },
            make_sized(2, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 90, "3 GB"),
        ];
        rank_results_mut_prefer(&mut pair, false, Some("en"));
        assert_eq!(
            pair[0].seeds, 100,
            "seeds decide; being inside a pack costs nothing"
        );
    }

    /// FRUGAL mode, on the real Star City S01E08 list: on a phone paying by the
    /// megabyte the right answer is the smallest watchable file, not the best.
    /// The same list that gives a 11.85 GB 2160p on the monitor should give about
    /// a gigabyte here — the difference between an episode and a monthly quota.
    #[test]
    fn test_frugal_mode_picks_the_smallest_encode() {
        let mut results = star_city_s01e08_live_candidates();
        results.push({
            let mut r = make_sized(
                16,
                "Star.City.S01E08.2160p.ATVP.WEB-DL.DV.HDR.H.265.RGzsRutracker.mkv",
                48,
                "11.85 GB",
            );
            r.file_index = Some(7);
            r
        });
        rank_results_mut_opts(
            &mut results,
            RankOpts {
                transcoding: false, // still VLC — frugal is about bytes, not decoding
                original_language: Some("en"),
                pref: QualityPref::Saver,
                runtime_min: None,
            },
        );
        assert!(
            results[0].size.contains("1001.27 MB"),
            "frugal should pick the 1.00 GB x265; got {:?} at {:?}",
            results[0].size,
            results[0].title
        );
        // 2160p sorts last in frugal, whatever its seeds: it is the single most
        // expensive thing on the list.
        let four_k = results
            .iter()
            .position(|r| r.title.contains("2160p"))
            .unwrap();
        assert!(
            four_k >= results.len() - 2,
            "4K must sink in frugal mode; got {four_k}"
        );

        // …and the SAME list, not frugal, still puts the 4K first.
        let mut normal = star_city_s01e08_live_candidates();
        normal.push({
            let mut r = make_sized(
                16,
                "Star.City.S01E08.2160p.ATVP.WEB-DL.DV.HDR.H.265.RGzsRutracker.mkv",
                48,
                "11.85 GB",
            );
            r.file_index = Some(7);
            r
        });
        rank_results_mut_prefer(&mut normal, false, Some("en"));
        assert!(normal[0].title.contains("2160p"));
    }

    /// The Diplomat S03E07, copied verbatim from the live server 2026-09-06 — the
    /// case that produced the quality control. At the time both 2160p sources sat
    /// under the 20-seed viability bar, and the larger-seeded one is also under the
    /// bits-per-pixel floor (10.6 Mbps against the best 1080p's 6.6, a ratio of
    /// 0.40 where the floor cuts at 0.50). The bar was removed later the same day,
    /// so on Auto the fixture now yields the 5.64 GB 2160p; the starved 3.14 GB one
    /// still ranks below the good 1080p, which is the floor doing its job.
    fn diplomat_s03e07_live_candidates() -> Vec<TorrentResult> {
        vec![
            make_sized(
                1,
                "The.Diplomat.US.S03E07.1080p.WEB.h264-GRACE[EZTVx.to].mkv",
                46,
                "1.95 GB",
            ),
            make_sized(
                2,
                "The Diplomat (2023) - S03E07 - PNG (1080p NF WEB-DL x265 Silence).mkv",
                106,
                "1.74 GB",
            ),
            make_sized(
                3,
                "The.Diplomat.US.S03E07.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                21,
                "479.11 MB",
            ),
            make_sized(
                4,
                "The.Diplomat.US.S03E07.480p.x264-mSD[EZTVx.to].mkv",
                53,
                "358.47 MB",
            ),
            make_sized(
                23,
                "The Diplomat S03E07 PNG 2160p NF WEB-DL DDP5 1 Atmos H 265-XEBEC.mkv",
                5,
                "5.64 GB",
            ),
            make_sized(
                24,
                "The.Diplomat.S03E07.PNG.2160p.10bit.NF.WEB-DL.DDP5.1.HEVC-Vyndros.mkv",
                15,
                "3.14 GB",
            ),
        ]
    }

    /// Auto keeps both guards, so the thin 4K stays down. This is the behaviour
    /// that prompted the question, and it is correct on its own terms.
    #[test]
    fn test_auto_now_reaches_the_4k_the_seed_bar_used_to_hide() {
        // SUPERSEDED 2026-09-06. This asserted that Auto leaves a thin-swarm 4K
        // below the 1080p, which was true while the seed-viability bar existed and
        // was exactly the complaint: the 19 Mbps 2160p of this episode was withheld
        // on a 5-seed tracker claim. With the bar gone, Auto reaches it, and
        // whether it can actually be delivered is settled by racing and the stall
        // gate rather than predicted.
        let mut r = diplomat_s03e07_live_candidates();
        rank_results_mut_prefer(&mut r, false, Some("en"));
        assert!(r[0].title.contains("2160p"), "got {:?}", r[0].title);
        assert!(
            r[0].size.contains("5.64"),
            "the un-starved 4K, not the thin one; got {:?}",
            r[0].size
        );
        // The 3.14 GB 2160p is still held back — by the bits-per-pixel floor, which
        // is a judgement about PICTURE and stays. 10.6 Mbps over four times the
        // pixels is 0.40 of the best 1080p's bytes-per-pixel, under the 0.50 floor.
        let thin = r.iter().position(|x| x.size.contains("3.14")).unwrap();
        let hd = r.iter().position(|x| x.size.contains("1.95")).unwrap();
        assert!(thin > hd, "a starved 4K still ranks below a good 1080p");
    }

    /// Asking for 4K skips BOTH guards, and yields the BEST of the 4Ks rather than
    /// an arbitrary one: 5.64 GB beats 3.14 GB on the bitrate tier.
    #[test]
    fn test_asking_for_4k_overrides_both_guards() {
        let mut r = diplomat_s03e07_live_candidates();
        rank_results_mut_opts(
            &mut r,
            RankOpts {
                transcoding: false,
                original_language: Some("en"),
                pref: QualityPref::ForceUhd,
                runtime_min: None,
            },
        );
        assert!(r[0].title.contains("2160p"), "got {:?}", r[0].title);
        assert!(
            r[0].size.contains("5.64"),
            "the fatter 4K wins; got {:?}",
            r[0].size
        );
        assert!(
            r[1].title.contains("2160p"),
            "both 4Ks rise; got {:?}",
            r[1].title
        );
    }

    /// Capping at 1080p is NOT the same as saver: it wants the fattest 1080p, not
    /// the smallest. A screen that cannot use the pixels on a connection that can
    /// afford the bytes. (No runtime is given here, so there is no ceiling; with
    /// one, the capped mode takes the best-seeded 1080p that is good enough.)
    #[test]
    fn test_capping_to_hd_still_wants_the_fattest_1080p() {
        let mut r = diplomat_s03e07_live_candidates();
        rank_results_mut_opts(
            &mut r,
            RankOpts {
                transcoding: false,
                original_language: Some("en"),
                pref: QualityPref::CapHd,
                runtime_min: None,
            },
        );
        assert!(!r[0].title.contains("2160p"));
        assert!(r[0].size.contains("1.95"), "got {:?}", r[0].size);
    }

    /// Saver caps AND inverts: the smallest watchable file, roughly a tenth of the
    /// bytes of the 4K.
    #[test]
    fn test_saver_takes_the_smallest() {
        let mut r = diplomat_s03e07_live_candidates();
        rank_results_mut_opts(
            &mut r,
            RankOpts {
                transcoding: false,
                original_language: Some("en"),
                pref: QualityPref::Saver,
                runtime_min: None,
            },
        );
        assert!(!r[0].title.contains("2160p"));
        assert!(
            r[0].size.contains("479"),
            "smallest 1080p; got {:?}",
            r[0].size
        );
    }

    /// The wire form is forgiving: a stale client or a hand-typed URL degrades to
    /// the ranker's own judgement rather than erroring.
    #[test]
    fn test_quality_pref_parsing() {
        use QualityPref::*;
        assert_eq!(QualityPref::from_param(Some("uhd")), ForceUhd);
        assert_eq!(QualityPref::from_param(Some("4K")), ForceUhd);
        assert_eq!(QualityPref::from_param(Some("hd")), CapHd);
        assert_eq!(QualityPref::from_param(Some("saver")), Saver);
        assert_eq!(
            QualityPref::from_param(Some("frugal")),
            Saver,
            "older spelling"
        );
        assert_eq!(
            QualityPref::from_param(Some("1")),
            Saver,
            "frugal=1 wire form"
        );
        assert_eq!(QualityPref::from_param(Some("nonsense")), Auto);
        assert_eq!(QualityPref::from_param(None), Auto);
        assert_eq!(QualityPref::from_param(Some("  UHD  ")), ForceUhd);
    }

    /// The 4K in this list has ONE seed. Preferring 2160p must not mean
    /// preferring a spinner, so it has to lose to every viable 1080p here.
    #[test]
    fn test_a_thinly_seeded_4k_is_now_reachable_and_measured_not_predicted() {
        // SUPERSEDED 2026-09-06. This asserted that a 1-seed 11 GB 2160p must not
        // rank near the top — true while the seed bar existed, and the reason the
        // bar was defensible. It is now reachable, deliberately: seed count is a
        // tracker-scrape claim rather than deliverable capacity, and this system
        // MEASURES delivery (racing below the race threshold, the stall gate, and
        // rotation past three dead sources) rather than guessing at it.
        //
        // The cost of being wrong moved from invisible-and-permanent (4K silently
        // withheld) to bounded-and-visible (a stall gate, a rotation, and a waiting
        // bar whose stripes stop moving).
        let mut results = star_city_s01e08_live_candidates();
        rank_results_mut_prefer(&mut results, false, Some("en"));
        let four_k = results
            .iter()
            .position(|r| r.title.contains("2160p"))
            .unwrap();
        assert_eq!(
            four_k, 0,
            "an un-starved 4K leads regardless of its seed count"
        );
        // Seeds still PREFER even though they no longer EXCLUDE: they remain the
        // final tiebreak between otherwise-equal sources.
        let mut tie = vec![
            make_sized(1, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 5, "3 GB"),
            make_sized(2, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 500, "3 GB"),
        ];
        rank_results_mut_prefer(&mut tie, false, Some("en"));
        assert_eq!(
            tie[0].seeds, 500,
            "equal in every other way, the fuller swarm wins"
        );
    }

    /// The same list on the Chromecast, whose panel is 1080p and whose path
    /// re-encodes through NVENC: 2160p stays demoted, and the bitrate tier still
    /// applies underneath the codec preference.
    #[test]
    fn test_ranking_keeps_4k_demoted_for_the_transcoding_target() {
        let mut results = star_city_s01e08_live_candidates();
        rank_results_mut_prefer(&mut results, true, Some("en"));
        let four_k = results
            .iter()
            .position(|r| r.title.contains("2160p"))
            .unwrap();
        assert_eq!(
            four_k,
            results.len() - 1,
            "4K ranks last for a 1080p screen"
        );
    }

    /// A well-seeded 4K DOES win on the monitor — the reversal is real, not
    /// cosmetic. Synthetic seed count, because no such release existed for this
    /// episode; everything else is the real list.
    #[test]
    fn test_ranking_prefers_a_well_seeded_4k_on_the_monitor() {
        let mut results = star_city_s01e08_live_candidates();
        results.push(make_sized(
            99,
            "Star.City.S01E08.HDR.2160p.WEB.h265-Group",
            120,
            "11.28 GB",
        ));
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert!(
            results[0].title.contains("2160p"),
            "got {:?}",
            results[0].title
        );
        // …and the identical list still puts it LAST on the Chromecast.
        let mut chromecast = star_city_s01e08_live_candidates();
        chromecast.push(make_sized(
            99,
            "Star.City.S01E08.HDR.2160p.WEB.h265-Group",
            120,
            "11.28 GB",
        ));
        rank_results_mut_prefer(&mut chromecast, true, Some("en"));
        assert!(chromecast.last().unwrap().title.contains("2160p"));
    }

    #[test]
    fn test_size_tier_bands() {
        let big = make_sized(1, "X.1080p.mkv", 100, "2.33 GB");
        let small = make_sized(2, "X.1080p.mkv", 100, "1001.27 MB");
        assert!(
            size_tier(&big) < size_tier(&small),
            "bigger file = better band"
        );

        // Encode-to-encode noise must not become a DECISIVE difference. Fixed
        // band boundaries cannot promise an exact tie — two sizes 12% apart can
        // still straddle one, which is the price of a per-result value (the
        // pairwise-ratio alternative is the non-transitive comparator this
        // ranker is on record as having been broken by). What must hold is that
        // small differences move at most one band while real ones move several,
        // so noise is worth at most a nudge and a genuine step up in bitrate wins.
        let a = make_sized(1, "X.1080p.mkv", 100, "2.33 GB");
        let b = make_sized(2, "X.1080p.mkv", 100, "2.60 GB");
        assert!(
            size_tier(&a).abs_diff(size_tier(&b)) <= 1,
            "a 12% difference must be worth at most one band"
        );
        let much_bigger = make_sized(3, "X.1080p.mkv", 100, "5.09 GB");
        assert!(
            size_tier(&a).abs_diff(size_tier(&much_bigger)) >= 3,
            "a 2.2x difference must be decisive"
        );

        // An unparseable size ranks last rather than winning by accident.
        let unknown = make_sized(3, "X.1080p.mkv", 100, "");
        assert!(size_tier(&unknown) > size_tier(&small));
    }

    /// Bitrate must never outrank language: a fat French release still loses to
    /// a leaner English one, because the fat one is unwatchable rather than soft.
    #[test]
    fn test_bitrate_does_not_override_language() {
        let mut results = vec![
            make_sized(
                1,
                "Star City S01E08 MULTI 1080p WEB H264-Group.mkv",
                300,
                "5.09 GB",
            ),
            make_sized(
                2,
                "Star.City.S01E08.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                274,
                "1001.27 MB",
            ),
        ];
        rank_results_mut_prefer(&mut results, false, Some("en"));
        assert!(
            results[0].title.contains("MeGusta"),
            "got {:?}",
            results[0].title
        );
    }

    /// SUPERSEDED 2026-09-05: this pinned "single file wins despite fewer seeds",
    /// which was tier 1 for the ranker's whole life. The penalty is gone — see the
    /// NO PACK PENALTY note in the comparator — so the same fixture must now rank
    /// by seeds like anything else. Kept rather than deleted because the fixture
    /// is the one that documents what the old behaviour WAS.
    #[test]
    fn test_pack_membership_no_longer_decides_the_ranking() {
        let mut results = vec![
            make_result(1, "Movie.x264.mkv", 100, Some(3)), // an episode inside a pack
            make_result(2, "Movie.x264.mkv", 50, Some(0)),  // standalone
        ];
        rank_results_mut(&mut results);
        assert_eq!(
            results[0].seeds, 100,
            "with the penalty removed, a pack file ranks on its own merits"
        );
    }

    #[test]
    fn test_ranking_keeps_dead_swarms_but_orders_them_low() {
        // 2026-07-04: dead swarms are KEPT (the web remote marks them red so
        // the user sees + avoids them) but ranked LOW — the well-seeded source
        // wins. Anchor: The Last Viking 2-seed/1-seed disaster.
        let mut results = vec![
            make_result(1, "Movie.2025.1080p.x264.mkv", 2, Some(0)), // dead
            make_result(2, "Movie.2025.1080p.x265.mkv", 200, Some(0)), // viable
            make_result(3, "Movie.2025.720p.x264.mkv", 1, Some(0)),  // dead
        ];
        rank_results_mut(&mut results);
        assert_eq!(results.len(), 3, "dead swarms are kept, not dropped");
        assert_eq!(results[0].seeds, 200, "well-seeded source ranks first");
        assert!(results.last().unwrap().seeds < 5, "a dead swarm ranks last");
    }

    #[test]
    fn test_ranking_h264_over_hevc_with_enough_seeds() {
        let mut results = vec![
            make_result(1, "Movie.x265.mkv", 100, Some(0)), // HEVC, well-seeded
            make_result(2, "Movie.x264.mkv", 20, Some(0)),  // H.264, decent seeds
        ];
        rank_results_mut(&mut results);
        // v3.1.0: tier 4 (H.264 > HEVC) still applies when both are the
        // same resolution (here both unknown). H.264 wins because 20 ≥ 5
        // threshold — same behavior as v3.0.0 for this fixture.
        assert_eq!(results[0].title, "Movie.x264.mkv");
    }

    #[test]
    fn test_ranking_h264_at_exact_threshold() {
        // Exactly 5 seeds = threshold met, H.264 should win (tier 4)
        let mut results = vec![
            make_result(1, "Movie.x265.mkv", 100, Some(0)),
            make_result(2, "Movie.x264.mkv", 5, Some(0)), // exactly at threshold
        ];
        rank_results_mut(&mut results);
        assert_eq!(results[0].title, "Movie.x264.mkv");
    }

    #[test]
    fn test_ranking_both_h264_sorts_by_seeds() {
        let mut results = vec![
            make_result(1, "Movie.x264.FLEET.mkv", 10, Some(0)),
            make_result(2, "Movie.x264.YTS.mp4", 50, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert_eq!(results[0].seeds, 50); // tier 5 seed tiebreak within same codec tier
    }

    #[test]
    fn test_ranking_both_hevc_sorts_by_seeds() {
        let mut results = vec![
            make_result(1, "Movie.x265.10Bit.mkv", 200, Some(0)),
            make_result(2, "Movie.HEVC.mkv", 50, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert_eq!(results[0].seeds, 200);
    }

    #[test]
    fn test_is_hevc_case_insensitive() {
        assert!(is_hevc_from_title("Movie.X265.mkv"));
        assert!(is_hevc_from_title("Movie.HEVC.mkv"));
        assert!(is_hevc_from_title("Movie.H.265.MKV"));
    }

    #[test]
    fn test_ranking_well_seeded_hevc_over_dead_h264() {
        let mut results = vec![
            make_result(1, "Movie.x265.mkv", 100, Some(0)), // HEVC, well-seeded
            make_result(2, "Movie.x264.mkv", 2, Some(0)),   // H.264, nearly dead
        ];
        rank_results_mut(&mut results);
        // H.264 has only 2 seeds, below the tier 4 viability threshold of 5,
        // so tier 4 doesn't fire and we fall through to tier 5 seed tiebreak:
        // 100 > 2 → HEVC wins. Same behavior as v3.0.0 for this fixture.
        assert_eq!(results[0].title, "Movie.x265.mkv");
    }

    // --- Seed-disparity override (May 13, 2026 v3.4.0) ---
    //
    // Apr 13, 2026 (sic — May 13) incident: searching `The Boys` S05E07
    // returned a Cinecalidad 1080p H.264 release with 99 seeds as the
    // tier-4 winner ahead of a MeGusta 1080p HEVC release with 7116 seeds
    // (72× more). librqbit couldn't fetch the H.264 swarm's first piece
    // before ffmpeg's reconnect budget expired (50 bytes + EBML parse
    // failure + 0 segments + 75 s blue-cast icon). The MeGusta release
    // would have started streaming within seconds. The fix: when the HEVC
    // alternative has ≥30× the seeds of the H.264 tier-4 winner, override
    // the codec preference. Rationale: 1080p HEVC→H.264 NVENC transcode
    // on the server's GTX 1650 adds 5-10 s of cold-start cost; a starved
    // swarm adds *minutes* (or fails entirely). The latency tradeoff
    // flips.

    #[test]
    fn test_ranking_may13_2026_apr13_incident_cinecalidad_vs_megusta() {
        // Exact fixture from the May 13 2026 The Boys S05E07 incident.
        // Cinecalidad H.264 1080p with 99 seeds was tier-4 winner under
        // v3.1.0 even though MeGusta HEVC 1080p had 7116 seeds (72×).
        // Under v3.4.0 disparity override, MeGusta must win.
        let mut results = vec![
            make_result(1, "The.Boys.S05E07.2026.WEB-DL.1080p-Dual-Lat", 99, None),
            make_result(
                2,
                "The.Boys.S05E07.The.Frenchman.the.Female.and.the.Man.Called.Mothers.Milk.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                7116,
                Some(0),
            ),
        ];
        rank_results_mut(&mut results);
        assert!(
            is_hevc_from_title(&results[0].title),
            "HEVC release with 72× more seeds should win the v3.4.0 disparity override — got {:?}",
            results[0].title
        );
        assert_eq!(results[0].seeds, 7116);
    }

    #[test]
    fn test_ranking_seed_disparity_at_exact_30x_threshold() {
        // Boundary: 30× exactly should trigger the override (≥, not >).
        let mut results = vec![
            make_result(1, "Movie.1080p.x264.mkv", 100, Some(0)),
            make_result(2, "Movie.1080p.x265.mkv", 3000, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            is_hevc_from_title(&results[0].title),
            "30× disparity is exactly the threshold — HEVC should win"
        );
    }

    #[test]
    fn test_ranking_seed_disparity_just_below_30x_keeps_h264_preference() {
        // 29.99× — codec preference still wins. Pins the boundary on the
        // other side so the threshold doesn't drift silently if the
        // constant is touched.
        let mut results = vec![
            make_result(1, "Movie.1080p.x264.mkv", 100, Some(0)),
            make_result(2, "Movie.1080p.x265.mkv", 2999, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            !is_hevc_from_title(&results[0].title),
            "29.99× disparity — H.264 preference still wins; got {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_seed_disparity_does_not_override_resolution_tier() {
        // Disparity check is INSIDE tier 4 (same resolution). A 720p HEVC
        // with massive seeds must NOT promote over a viable 1080p H.264.
        // Tier 3 (resolution) fires before tier 4 disparity check.
        let mut results = vec![
            make_result(1, "Movie.1080p.x264.mkv", 100, Some(0)),
            make_result(2, "Movie.720p.x265.mkv", 10000, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "1080p H.264 with viable seeds beats 720p HEVC regardless of swarm — got {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_seed_disparity_does_not_override_dv_gate() {
        // Tier 2 (non-DV > DV) is a HARD GPU gate. Even a massive seed
        // advantage on a DV release cannot promote it over a non-DV
        // alternative (NVENC on the server's GTX 1650 can't decode DV RPU).
        let mut results = vec![
            make_result(1, "Movie.1080p.DV.HEVC.mkv", 10000, Some(0)),
            make_result(2, "Movie.1080p.x264.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            !has_dolby_vision_in_title(&results[0].title),
            "DV gate must fire before disparity check — got {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_seed_disparity_handles_zero_seed_h264() {
        // Edge case: H.264 has 0 seeds. Any positive HEVC seed count
        // satisfies "≥30× more". The `max(1)` saturating-multiply guard
        // prevents division-by-zero / overflow at this boundary.
        let mut results = vec![
            make_result(1, "Movie.1080p.x264.mkv", 0, Some(0)),
            make_result(2, "Movie.1080p.x265.mkv", 50, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            is_hevc_from_title(&results[0].title),
            "HEVC with any positive seeds beats H.264 with 0 seeds — got {:?}",
            results[0].title
        );
    }

    // --- Transitivity guard (May 13, 2026 v3.4.1) ---
    //
    // The May 13 PM Night Manager S02E05 search exposed a non-transitive sort
    // comparator in v3.4.0's `rank_results_mut`. With three results:
    //   A = (1080p, HEVC, 65 seeds)  — single-file
    //   B = (720p,  H.264, 51 seeds) — single-file
    //   C = (1080p, H.264, 17 seeds) — single-file
    //
    // The pairwise tier decisions form a 3-cycle:
    //   A > B  (tier 3: 1080p > 720p, A has ≥50-seed viability)
    //   C > A  (tier 4: H.264 > HEVC, 17 ≥ 5, disparity 3.8× < 30×)
    //   B > C  (tier 3 skips — C is 1080p but only 17 seeds, below viability;
    //            tier 4 skips — same codec; tier 5: 51 > 17)
    //
    // Rust's `sort_by` requires a TOTAL order from the comparator; non-transitive
    // input → undefined output. v3.4.0 happened to land on [A, B, C] which
    // violates tier 4 between A and C.
    //
    // Root cause: tier 3's seed-viability gate is asymmetric — it ONLY checks
    // the higher-resolution operand's seeds. When the higher-res operand is
    // below the viability floor, tier 3 falls through entirely, and tier 5
    // can let a lower-res-but-better-seeded result outrank it. But tier 3
    // doesn't "remember" that fall-through when comparing two SAME-resolution
    // results where one is viable and one isn't.
    //
    // Fix (v3.4.1): collapse "resolution_tier + viability" into a single
    // `effective_res_tier` value at tier 3. Unviable seeds at a target
    // resolution are demoted into a lower bucket so they sort BELOW any viable
    // lower-resolution result. Total ordering restored.

    #[test]
    fn test_ranking_no_cycle_on_may13_s02e05_fixture() {
        // The exact 3-way comparator cycle from the May 13 Night Manager S02E05
        // incident. What this test is FOR is transitivity: Rust's sort_by requires
        // a total order, and non-transitive input produces undefined output.
        //
        // 2026-09-06: it used to assert one specific ordering (A > B > C), which
        // was a CONSEQUENCE of the seed-viability floor demoting C. That floor is
        // gone, so the ordering moved — and the ordering was never the point. It
        // now asserts the property directly: every permutation of the same three
        // inputs must produce the SAME result. That survives the next tier change,
        // which the hard-coded ordering did not.
        let a = make_result(0, "NM.S02E05.1080p.HEVC.10bit.mkv", 65, Some(0));
        let b = make_result(0, "NM.S02E05.720p.H.264.mkv", 51, Some(0));
        let c = make_result(0, "NM.S02E05.1080p.H.264.mkv", 17, Some(0));

        let mut canonical: Option<Vec<String>> = None;
        for (x, y, z) in [
            (a.clone(), b.clone(), c.clone()),
            (a.clone(), c.clone(), b.clone()),
            (b.clone(), a.clone(), c.clone()),
            (b.clone(), c.clone(), a.clone()),
            (c.clone(), a.clone(), b.clone()),
            (c.clone(), b.clone(), a.clone()),
        ] {
            let mut results = vec![x, y, z];
            rank_results_mut(&mut results);
            let order: Vec<String> = results.iter().map(|r| r.title.clone()).collect();
            match &canonical {
                None => canonical = Some(order),
                Some(first) => assert_eq!(
                    &order, first,
                    "input order changed the result — the comparator is not a total order"
                ),
            }
        }
        // And pin what that stable answer currently is, so a behaviour change is
        // visible rather than silent: both 1080p entries now share a resolution
        // band, and the codec tier picks the H.264 one for a transcoding target.
        let order = canonical.unwrap();
        assert!(
            order[0].contains("1080p"),
            "a 1080p leads; got {:?}",
            order[0]
        );
        assert!(order[2].contains("720p"), "720p last; got {:?}", order[2]);
    }

    #[test]
    fn test_effective_res_tier_classification_transcoding_target() {
        // The TRANSCODING mapping (chromecast / shannon — 1080p panels fed by
        // NVENC). Pure resolution ordering since 2026-09-06; the seed-viability
        // term that used to interleave here is gone, so seed count no longer
        // changes which bucket a release lands in.
        let r1080 = make_result(0, "X.1080p.x264.mkv", 50, Some(0));
        let r1080_thin = make_result(0, "X.1080p.x264.mkv", 2, Some(0));
        let r720 = make_result(0, "X.720p.x264.mkv", 100, Some(0));
        let r480 = make_result(0, "X.480p.x264.mkv", 50, Some(0));
        let r2160 = make_result(0, "X.2160p.x265.mkv", 500, Some(0));
        let r_unknown = make_result(0, "X.no.resolution.tag.mkv", 1000, Some(0));

        assert_eq!(effective_res_tier(&r1080, true, None), 0);
        assert_eq!(effective_res_tier(&r720, true, None), 1);
        assert_eq!(effective_res_tier(&r480, true, None), 2);
        assert_eq!(
            effective_res_tier(&r2160, true, None),
            3,
            "4K last for a 1080p panel"
        );
        assert_eq!(effective_res_tier(&r_unknown, true, None), 4);
        assert_eq!(
            effective_res_tier(&r1080_thin, true, None),
            effective_res_tier(&r1080, true, None),
            "a thin swarm no longer changes the resolution bucket"
        );
    }

    /// The NATIVE-decode mapping (vlc / phone — the 4K monitor). Same function,
    /// opposite verdict on 2160p, and that reversal is the whole point: a 1080p
    /// source is upscaled 2x on that panel and reads as soft at close distance
    /// however high its bitrate is.
    #[test]
    fn test_effective_res_tier_classification_native_target() {
        // The NATIVE mapping (vlc / phone — the 4K monitor). 2160p first, and since
        // 2026-09-06 the only thing that can push it down is the bits-per-pixel
        // floor, which is about PICTURE. Seed count no longer participates: whether
        // a swarm can deliver is measured downstream, not predicted here.
        let r2160 = make_result(0, "X.2160p.x265.mkv", 60, Some(0));
        let r2160_thin = make_result(0, "X.2160p.x265.mkv", 3, Some(0));
        let r1080 = make_result(0, "X.1080p.x264.mkv", 900, Some(0));
        let r720 = make_result(0, "X.720p.x264.mkv", 900, Some(0));

        assert_eq!(effective_res_tier(&r2160, false, None), 0);
        assert_eq!(effective_res_tier(&r1080, false, None), 1);
        assert_eq!(effective_res_tier(&r720, false, None), 3);
        assert_eq!(
            effective_res_tier(&r2160_thin, false, None),
            effective_res_tier(&r2160, false, None),
            "three seeds and sixty seeds land in the same bucket now"
        );
        // The two targets still genuinely disagree about 4K.
        assert!(effective_res_tier(&r2160, false, None) < effective_res_tier(&r1080, false, None));
        assert!(effective_res_tier(&r2160, true, None) > effective_res_tier(&r1080, true, None));
    }

    #[test]
    fn test_ranking_existing_h264_preference_unchanged_when_no_disparity() {
        // Sanity pin: when the seed ratio is normal (here ~5×), the
        // existing H.264 > HEVC tier-4 preference still applies. Guards
        // against the disparity override silently regressing the common
        // case.
        let mut results = vec![
            make_result(1, "Movie.1080p.x265.mkv", 500, Some(0)),
            make_result(2, "Movie.1080p.x264.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            !is_hevc_from_title(&results[0].title),
            "5× disparity is below threshold — H.264 preference wins; got {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_dolby_vision_hevc_demoted_below_plain_hevc() {
        // Same resolution (2160p), same codec class (HEVC), similar seeds —
        // non-DV HEVC must win because NVENC can't decode DV RPU cleanly.
        // v3.1.0: tier 2 (non-DV > DV) fires first and picks the HDR10 release.
        let mut results = vec![
            make_result(1, "Movie.2160p.DV.HDR.HEVC.mkv", 800, Some(0)),
            make_result(2, "Movie.2160p.HDR10.HEVC.mkv", 600, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert_eq!(results[0].title, "Movie.2160p.HDR10.HEVC.mkv");
    }

    #[test]
    fn test_ranking_h264_still_beats_dolby_vision_hevc() {
        // Real-world S05E01 search shape: a healthy 1080p H.264 release and
        // the problematic 2160p Dolby Vision HEVC release. The H.264 must win
        // unambiguously — under v3.1.0 this wins via tier 2 (non-DV > DV)
        // immediately. Under v3.0.0 it would have won via tier 2 (H.264 > HEVC)
        // → same outcome, different reason.
        let mut results = vec![
            make_result(
                1,
                "The.Boys.S05E01.2160p.AMZN.WEB-DL.DV.HDR.H.265-FLUX.mkv",
                783,
                Some(0),
            ),
            make_result(
                2,
                "The.Boys.S05E01.1080p.WEB-DL.DUAL.5.1.H.264.mkv",
                1433,
                Some(0),
            ),
        ];
        rank_results_mut(&mut results);
        assert_eq!(
            results[0].title,
            "The.Boys.S05E01.1080p.WEB-DL.DUAL.5.1.H.264.mkv"
        );
    }

    // --- Resolution preference tier (Apr 15, 2026 v3.0.0) ---
    //
    // These tests use the extracted `rank_results_mut` so they track
    // production exactly. Older tests above still inline the sort closure
    // (legacy tech debt); new tests should all go through `rank_results_mut`.

    // --- Show-title filter for spurious Torrentio results (Apr 15, 2026) ---

    #[test]
    fn test_extract_significant_tokens_strips_stop_words() {
        assert_eq!(
            extract_significant_tokens("The Boys"),
            vec!["boys".to_string()]
        );
        assert_eq!(
            extract_significant_tokens("Game of Thrones"),
            vec!["game".to_string(), "thrones".to_string()]
        );
        assert_eq!(
            extract_significant_tokens("The Lord of the Rings"),
            vec!["lord".to_string(), "rings".to_string()]
        );
        // No stop words at all
        assert_eq!(
            extract_significant_tokens("Breaking Bad"),
            vec!["breaking".to_string(), "bad".to_string()]
        );
        // Single significant token
        assert_eq!(extract_significant_tokens("Lost"), vec!["lost".to_string()]);
        // Punctuation split
        assert_eq!(
            extract_significant_tokens("Dr. Who"),
            vec!["dr".to_string(), "who".to_string()]
        );
        // Empty
        assert_eq!(extract_significant_tokens(""), Vec::<String>::new());
        // All stop words (edge case — filter should be skipped)
        assert_eq!(extract_significant_tokens("The"), Vec::<String>::new());
    }

    #[test]
    fn test_filter_drops_french_chef_for_the_boys_query() {
        // The Apr 15 live incident: searching "The Boys" S05E03 returned
        // a French Chef release as the top-seeded candidate. Token filter
        // must drop it because "boys" (the only significant token of
        // "The Boys") doesn't appear in the French Chef filename.
        let results = vec![
            make_result(
                1,
                "The.French.Chef.Season.05.03of20.Queen.of.Sheba.Cake.WEB-DL.x264.AAC.mp4",
                820,
                Some(0),
            ),
            make_result(
                2,
                "The.Boys.S05E03.Every.One.of.You.Sons.of.Bitches.1080p.AMZN.WEB-DL.H264.FLUX.mkv",
                513,
                Some(0),
            ),
        ];
        let filtered = filter_results_by_show_title(results, "The Boys");
        assert_eq!(filtered.len(), 1, "French Chef should have been dropped");
        assert!(
            filtered[0].title.contains("Boys"),
            "Remaining result should be the Boys release. Got: {:?}",
            filtered[0].title
        );
    }

    #[test]
    fn test_filter_fallback_when_everything_would_be_dropped() {
        // Safety net: if token filtering would leave zero results, return
        // the unfiltered list instead (with a warning). Better to give the
        // user SOMETHING to play than nothing at all.
        let results = vec![
            make_result(1, "Nothing.Matches.The.Query.mkv", 100, Some(0)),
            make_result(2, "Another.Release.mkv", 50, Some(0)),
        ];
        let filtered = filter_results_by_show_title(results, "Breaking Bad");
        assert_eq!(
            filtered.len(),
            2,
            "Filter should fall back to unfiltered when it would drop everything"
        );
    }

    #[test]
    fn test_filter_empty_token_set_returns_unfiltered() {
        // Show title that's all stop words (extremely unlikely, but
        // extract_significant_tokens might return empty). Filter should
        // skip itself rather than explode or drop everything.
        let results = vec![make_result(1, "Some.Random.Release.mkv", 100, Some(0))];
        let filtered = filter_results_by_show_title(results, "The");
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn test_filter_multi_word_show_requires_all_significant_tokens() {
        // "Game of Thrones" → significant tokens [game, thrones]. A
        // release named "Game of Hearts" should be dropped (has "game"
        // but not "thrones"). A release named "Game.of.Thrones.S01E01"
        // should be kept.
        let results = vec![
            make_result(1, "Game.of.Thrones.S01E01.1080p.mkv", 500, Some(0)),
            make_result(2, "Game.of.Hearts.S01E01.mkv", 500, Some(0)),
        ];
        let filtered = filter_results_by_show_title(results, "Game of Thrones");
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].title.contains("Thrones"));
    }

    #[test]
    fn test_filter_passes_through_case_insensitive() {
        // Release names use varying case; match must be case-insensitive.
        let results = vec![make_result(1, "THE.BOYS.S05E03.1080P.MKV", 100, Some(0))];
        let filtered = filter_results_by_show_title(results, "The Boys");
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn test_filter_handles_separator_variants() {
        // Torrent filenames use dots/spaces/dashes/underscores. Since
        // match is substring on lowercased title, `boys` should match in
        // any separator layout.
        let cases = vec![
            "The.Boys.S05E03.FLUX.mkv",
            "The Boys S05E03 FLUX.mkv",
            "The-Boys-S05E03-FLUX.mkv",
            "The_Boys_S05E03_FLUX.mkv",
        ];
        for c in cases {
            let results = vec![make_result(1, c, 100, Some(0))];
            let filtered = filter_results_by_show_title(results, "The Boys");
            assert_eq!(filtered.len(), 1, "failed to keep {:?}", c);
        }
    }

    #[test]
    fn test_resolution_tier_ordering_v31_policy() {
        // v3.1.0 policy: 1080p is the sweet spot, 2160p demoted below 480p
        // because the house TVs can't display 2160p natively and 4K NVENC
        // transcode is wasted effort + bandwidth.
        assert_eq!(resolution_tier("Movie.1080p.WEB-DL.mkv"), 0);
        assert_eq!(resolution_tier("The Boys S05E03 1080p AMZN"), 0);
        assert_eq!(resolution_tier("Movie.720p.WEB-DL.mkv"), 1);
        assert_eq!(resolution_tier("Movie.480p.x264.mkv"), 2);
        assert_eq!(resolution_tier("Movie.2160p.HDR.x265.mkv"), 3);
        assert_eq!(resolution_tier("Movie.4K.HDR.mkv"), 3);
        assert_eq!(resolution_tier("Movie.UHD.BluRay.mkv"), 3);
        assert_eq!(resolution_tier("Movie.No.Resolution.Tag.mkv"), 4);
        // Space-separated (playWEB convention)
        assert_eq!(resolution_tier("The Boys S05E03 1080 p AMZN"), 0);
        // Sanity: 1080p ranks strictly better than 2160p
        assert!(
            resolution_tier("Movie.1080p.mkv") < resolution_tier("Movie.2160p.mkv"),
            "v3.1.0: 1080p must rank higher than 2160p"
        );
        // Sanity: 2160p is dead-last among known resolutions
        assert!(
            resolution_tier("Movie.2160p.mkv") > resolution_tier("Movie.480p.x264.mkv"),
            "v3.1.0: 2160p must rank BELOW 480p (wasted on 1080p TVs)"
        );
    }

    #[test]
    fn test_ranking_prefers_1080p_h264_over_720p_h264_with_viable_seeds() {
        // Apr 15 incident: S05E03 search returned 720p H.264 (734 seeds)
        // above 1080p H.264 (513 seeds). With the resolution tier, 1080p
        // wins because 513 ≥ 50 viable threshold.
        let mut results = vec![
            make_result(
                1,
                "The Boys S05E03 Every One of You Sons of Bitches 720p AMZN WEB-DL H 264-FLUX.mkv",
                734,
                Some(0),
            ),
            make_result(
                2,
                "The Boys S05E03 Every One of You Sons of Bitches 1080p AMZN WEB-DL H 264-FLUX.mkv",
                513,
                Some(0),
            ),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "1080p H.264 with 513 seeds should outrank 720p H.264 with 734 seeds. Got: {:?}",
            results[0].title
        );
    }

    /// The Diplomat S03E07, 2026-09-06, copied from `last_search.json` on the live
    /// server the evening it happened. Fredrik tapped #1 (the 4K) and watched #2.
    /// Deadloch S01E01, copied from the live server 2026-09-13 — the case that showed
    /// the floor was comparing codecs as though a byte meant the same in both.
    #[test]
    fn a_4k_hevc_is_not_starved_just_because_a_fat_h264_1080p_exists() {
        let mut r = vec![
            make_sized(1, "Deadloch.S01E01.1080p.WEB.H264-GGWP.mkv", 40, "3.28 GB"),
            make_sized(
                2,
                "Deadloch.S01E01.2160p.AMZN.WEB-DL.DDP5.1.HDR.HEVC-CMRG.mkv",
                12,
                "6.22 GB",
            ),
        ];
        let bpp = best_1080p_bytes_per_pixel(&r, None);
        assert!(
            !is_starved_4k(&r[1], bpp),
            "unweighted this measured 0.47 against a 0.50 floor and was refused; \
             HEVC gets more picture from a byte, so it is not starved"
        );
        rank_results_mut_prefer(&mut r, false, Some("en"));
        assert!(r[0].title.contains("2160p"), "got {:?}", r[0].title);
    }

    #[test]
    fn the_starvation_floor_still_catches_a_genuinely_thin_4k() {
        // The weight must not become a free pass. A 2160p HEVC has to carry real data,
        // not merely be HEVC: against the same 3.28 GB 1080p, 2 GB is 0.26 weighted.
        let r = vec![
            make_sized(1, "Show.S01E01.1080p.WEB.H264-Grp.mkv", 40, "3.28 GB"),
            make_sized(2, "Show.S01E01.2160p.WEB.HEVC-Grp.mkv", 40, "2 GB"),
        ];
        let bpp = best_1080p_bytes_per_pixel(&r, None);
        assert!(is_starved_4k(&r[1], bpp));
    }

    #[test]
    fn test_a_race_may_not_substitute_a_1080p_for_the_4k_that_was_chosen() {
        let four_k = "The Diplomat S03E07 PNG 2160p NF WEB-DL DDP5 1 Atmos H 265-XEBEC.mkv";
        let hd = "The.Diplomat.S03E07.PNG.1080p.NF.WEB-DL.H.264-EniaHD.mkv";
        let other_4k = "The.Diplomat.S03E07.2160p.WEB-DL.H.265-Other.mkv";
        let sd = "The.Diplomat.S03E07.480p.x264-mSD.mkv";

        assert!(
            !race_candidate_is_not_a_downgrade(hd, four_k),
            "the 1080p that actually won this race must no longer be a candidate"
        );
        assert!(
            race_candidate_is_not_a_downgrade(other_4k, four_k),
            "another 4K is a legitimate rescue — same picture, different swarm"
        );
        assert!(!race_candidate_is_not_a_downgrade(sd, four_k));

        // Sideways and upward are both fine, in every direction that is not down.
        assert!(
            race_candidate_is_not_a_downgrade(four_k, hd),
            "up is allowed"
        );
        assert!(
            race_candidate_is_not_a_downgrade(hd, hd),
            "equal is allowed"
        );
        assert!(!race_candidate_is_not_a_downgrade(sd, hd));
    }

    #[test]
    fn test_an_unreadable_resolution_may_not_stand_in_for_a_known_one() {
        let known = "Show.S01E01.2160p.WEB.x265-Grp.mkv";
        let unknown = "Show.S01E01.WEB-Grp.mkv";
        assert!(
            !race_candidate_is_not_a_downgrade(unknown, known),
            "a race that cannot prove equivalence must not switch"
        );
        // The mirror: when the CHOSEN source's resolution is unreadable there is
        // nothing to protect, so racing behaves exactly as it did before.
        assert!(race_candidate_is_not_a_downgrade(known, unknown));
        assert!(race_candidate_is_not_a_downgrade(unknown, unknown));
    }

    /// Torrentio's stream list for Project Hail Mary (2026), recorded from the
    /// live API on 2026-10-03: 184 streams, every `name`, `title`, `fileIdx` and
    /// filename hint verbatim. Only the `infoHash` values are removed — the ranker
    /// never reads them, and a public repo has no business carrying them.
    const F_TORRENTIO_PROJECT_HAIL_MARY: &str =
        include_str!("../tests/fixtures/torrentio/project_hail_mary_2026.json");

    /// Reflexivity, antisymmetry and both transitivities over a whole candidate
    /// set. The comparison matrix is computed once, so the cubic pass is array
    /// lookups and a real 166-release list stays cheap.
    fn assert_strict_total_order(set: &[TorrentResult], ctx: &RankCtx<'_>, label: &str) {
        let n = set.len();
        let m: Vec<std::cmp::Ordering> = set
            .iter()
            .flat_map(|a| set.iter().map(move |b| rank_cmp(a, b, ctx)))
            .collect();
        let at = |i: usize, j: usize| m[i * n + j];
        for i in 0..n {
            assert!(
                at(i, i).is_eq(),
                "{label}: not reflexive at {:?}",
                set[i].title
            );
            for j in 0..n {
                assert_eq!(
                    at(i, j),
                    at(j, i).reverse(),
                    "{label}: antisymmetry broke between {:?} and {:?}",
                    set[i].title,
                    set[j].title
                );
                for k in 0..n {
                    if at(i, j).is_lt() && at(j, k).is_lt() {
                        assert!(
                            at(i, k).is_lt(),
                            "{label}: transitivity broke: {:?} ({} seeds, {}) < {:?} ({} seeds, {}) < {:?} ({} seeds, {})",
                            set[i].title,
                            set[i].seeds,
                            set[i].size,
                            set[j].title,
                            set[j].seeds,
                            set[j].size,
                            set[k].title,
                            set[k].seeds,
                            set[k].size
                        );
                    }
                    // Equality must be transitive too, or ties become order-dependent.
                    if at(i, j).is_eq() && at(j, k).is_eq() {
                        assert!(
                            at(i, k).is_eq(),
                            "{label}: equality is not transitive: {:?}, {:?}, {:?}",
                            set[i].title,
                            set[j].title,
                            set[k].title
                        );
                    }
                }
            }
        }
    }

    /// 2026-10-03: searching for Project Hail Mary returned nothing at all — the
    /// sort panicked ("user-provided comparison function does not correctly
    /// implement a total order"), the handler died and the connection closed
    /// with an empty reply. Every search ranks for the TRANSCODING target first,
    /// whatever target was asked for, and the codec tier there was a pairwise
    /// seed-ratio rule. The grid test below had only ever run the native target,
    /// where that tier is skipped, so it passed throughout.
    #[test]
    fn test_real_torrentio_list_is_a_strict_total_order_for_every_target_and_pref() {
        let resp: Value = serde_json::from_str(F_TORRENTIO_PROJECT_HAIL_MARY).unwrap();
        let parsed = torrent_results_from_streams(&resp);
        assert_eq!(parsed.len(), 184, "the fixture is the whole recorded list");
        let results = filter_results_by_show_title(parsed, "Project Hail Mary");
        assert!(
            results.len() > 150,
            "the title filter kept only {} of 184",
            results.len()
        );
        for transcoding in [true, false] {
            for pref in [
                QualityPref::Auto,
                QualityPref::ForceUhd,
                QualityPref::CapHd,
                QualityPref::Saver,
            ] {
                // With and without a runtime: the ceiling is a tier like any other.
                for runtime_min in [None, Some(157)] {
                    let opts = RankOpts {
                        transcoding,
                        original_language: Some("en"),
                        pref,
                        runtime_min,
                    };
                    let ctx = RankCtx::for_set(&results, opts);
                    let label =
                        format!("transcoding={transcoding} pref={pref:?} runtime={runtime_min:?}");
                    assert_strict_total_order(&results, &ctx, &label);
                    // And the sort itself completes: this is the call that panicked.
                    let mut sorted = results.clone();
                    rank_results_mut_opts(&mut sorted, opts);
                    assert_eq!(sorted.len(), results.len());
                }
                // A second recorded list, with the year check's mark applied the
                // way a film search applies it, so that field is exercised too.
                let resp: Value = serde_json::from_str(F_TORRENTIO_BLADE_RUNNER_2049).unwrap();
                let mut other = filter_results_by_show_title(
                    torrent_results_from_streams(&resp),
                    "Blade Runner 2049",
                );
                for r in other.iter_mut() {
                    r.other_year = release_year_mismatch(&r.title, "Blade Runner 2049", 2017);
                }
                let opts = RankOpts {
                    transcoding,
                    original_language: Some("en"),
                    pref,
                    runtime_min: Some(164),
                };
                let ctx = RankCtx::for_set(&other, opts);
                assert_strict_total_order(
                    &other,
                    &ctx,
                    &format!("blade runner 2049 transcoding={transcoding} pref={pref:?}"),
                );
            }
        }
    }

    /// 2026-10-03, found on the same search. With 166 releases the list was cut
    /// to 40 by the TRANSCODING order before the native re-rank ever saw it, so
    /// a VLC search came back as 37 x 1080p plus 3 TeleSync and not one 2160p.
    /// (Any preference re-rank had the same limit: it could only reorder those
    /// forty. On this list Saver's pick happened to be among them, so only the
    /// 2160p half is asserted.)
    #[test]
    fn test_the_cut_follows_the_final_ranking_on_a_long_real_list() {
        let resp: Value = serde_json::from_str(F_TORRENTIO_PROJECT_HAIL_MARY).unwrap();
        let mut all =
            filter_results_by_show_title(torrent_results_from_streams(&resp), "Project Hail Mary");
        // What `torrentio_streams` hands back: everything, in transcoding order.
        rank_results_mut_prefer(&mut all, true, Some("en"));
        assert!(
            all.len() > MAX_RESULTS,
            "the case needs a list longer than the cap"
        );
        let count_4k =
            |r: &[TorrentResult]| r.iter().filter(|x| resolution_tier(&x.title) == 3).count();
        assert!(
            count_4k(&all) > 0,
            "the recorded list does hold 2160p releases"
        );

        // The old order of operations, pinned so the regression stays visible:
        // cut first, re-rank second.
        let mut cut_first = all.clone();
        cut_first.truncate(MAX_RESULTS);
        rank_results_mut_prefer(&mut cut_first, false, Some("en"));
        assert_eq!(count_4k(&cut_first), 0, "cutting first loses every 2160p");

        // Native target: rank, THEN cut.
        let mut native = all.clone();
        rank_results_mut_prefer(&mut native, false, Some("en"));
        truncate_ranked(&mut native);
        assert_eq!(native.len(), MAX_RESULTS);
        assert!(
            count_4k(&native) > 0,
            "a native target must be offered 2160p"
        );
    }

    /// The recorded Project Hail Mary list, title-filtered, as `torrentio_streams`
    /// holds it before ranking. The film runs 157 minutes (TMDB).
    fn project_hail_mary() -> Vec<TorrentResult> {
        let resp: Value = serde_json::from_str(F_TORRENTIO_PROJECT_HAIL_MARY).unwrap();
        filter_results_by_show_title(torrent_results_from_streams(&resp), "Project Hail Mary")
    }
    const PROJECT_HAIL_MARY_MIN: u32 = 157;

    fn ranked(mut r: Vec<TorrentResult>, opts: RankOpts<'_>) -> Vec<TorrentResult> {
        rank_results_mut_opts(&mut r, opts);
        r
    }
    fn gb(r: &TorrentResult) -> f64 {
        crate::server::parse_size_to_bytes(&r.size).unwrap_or(0) as f64 / 1e9
    }
    fn top(r: &[TorrentResult], n: usize) -> String {
        r.iter()
            .take(n)
            .map(|x| {
                format!(
                    "\n  {} | {} | {} seeds | {}",
                    x.quality, x.title, x.seeds, x.size
                )
            })
            .collect()
    }

    #[test]
    fn test_comparable_size_east_of_eden_prefers_healthier_4k_swarm() {
        let list: Vec<TorrentResult> = serde_json::from_str(include_str!(
            "../tests/fixtures/torrentio/east_of_eden_s01e05_ranked.json"
        ))
        .unwrap();
        let opts = RankOpts {
            transcoding: false,
            original_language: Some("en"),
            pref: QualityPref::Auto,
            runtime_min: Some(57),
        };
        let before = RankCtx::for_set(&list, opts);
        assert!(
            base_size_key(&list[0], &before) < base_size_key(&list[4], &before),
            "omitted codec tag penalized the larger source before seeds were considered"
        );
        for reverse in [false, true] {
            let mut input = list.clone();
            if reverse {
                input.reverse();
            }
            let result = ranked(input, opts);
            assert_eq!(
                (result[0].size.as_str(), result[0].seeds),
                ("8.43 GB", 52),
                "{}",
                top(&result, 10)
            );
            assert!(result[0].title.contains("RGzsRutracker"));
            assert_eq!(result.len(), list.len(), "all choices stay available");
        }
    }

    #[test]
    fn test_comparable_size_bands_do_not_chain_or_cross_quality_groups() {
        let make = |id, size: &str, seeds| {
            let mut r = make_result(id, "Example.2160p.WEB-DL.HEVC.mkv", seeds, Some(0));
            r.size = size.into();
            r.quality = "4k".into();
            r
        };
        let mut list = vec![
            make(1, "10 GB", 2),
            make(2, "9.1 GB", 50),
            make(3, "8.4 GB", 500),
            make(4, "3 GB", 5000),
        ];
        let opts = RankOpts {
            transcoding: false,
            original_language: Some("en"),
            pref: QualityPref::Auto,
            runtime_min: None,
        };
        let ctx = RankCtx::for_set(&list, opts);
        assert_eq!(rank_key(&list[0], &ctx).size, rank_key(&list[1], &ctx).size);
        assert!(
            rank_key(&list[2], &ctx).size > rank_key(&list[1], &ctx).size,
            "8.4 GB cannot join 10 GB through the intermediate 9.1 GB copy"
        );
        assert_eq!(ranked(list.clone(), opts)[0].seeds, 50);
        // A tiny heavily compressed copy does not gain enough size priority.
        assert_eq!(ranked(list.clone(), opts).last().unwrap().size, "3 GB");
        for pref in [QualityPref::ForceUhd, QualityPref::Saver] {
            let explicit = RankCtx::for_set(&list, RankOpts { pref, ..opts });
            assert!(
                explicit.comparable_sizes.is_empty(),
                "explicit size preference is unchanged"
            );
        }
        let mut dub = make(5, "10 GB", 10000);
        dub.title = "Example.2160p.RUS.DUBBED.HEVC.mkv".into();
        list.push(dub);
        let mut hd = make(6, "9.5 GB", 20000);
        hd.title = "Example.1080p.HEVC.mkv".into();
        hd.quality = "1080p".into();
        list.push(hd);
        let result = ranked(
            list,
            RankOpts {
                runtime_min: Some(57),
                ..opts
            },
        );
        assert_eq!(resolution_tier(&result[0].title), 3);
        assert!(!result[0].plays_only_by_hand());
    }

    /// 2026-10-04, "big enough but not too fat". With no ceiling the native pick
    /// for this film was a 75.71 GB disc remux with 26 seeds, and the
    /// streaming-grade 4Ks with a thousand seeds each ranked below every 1080p.
    #[test]
    fn test_enough_bitrate_ceiling_picks_a_sufficient_4k_over_a_remux() {
        let native = |pref, runtime_min| RankOpts {
            transcoding: false,
            original_language: Some("en"),
            pref,
            runtime_min,
        };
        let secs = f64::from(PROJECT_HAIL_MARY_MIN) * 60.0;

        // Runtime unknown: the ranking is exactly what it was before the ceiling.
        let before = ranked(project_hail_mary(), native(QualityPref::Auto, None));
        assert!(
            before[0].title.to_lowercase().contains("remux") && gb(&before[0]) > 70.0,
            "without a runtime the fattest clean 4K still leads:{}",
            top(&before, 4)
        );

        // Runtime known: a 4K that is enough, and the best-seeded of those.
        let after = ranked(
            project_hail_mary(),
            native(QualityPref::Auto, Some(PROJECT_HAIL_MARY_MIN)),
        );
        let pick = &after[0];
        assert_eq!(
            resolution_tier(&pick.title),
            3,
            "a 2160p leads:{}",
            top(&after, 6)
        );
        assert!(is_enough(pick, secs), "and it is enough:{}", top(&after, 6));
        assert!(
            gb(pick) < 40.0 && pick.seeds > 1000,
            "a streaming-grade 4K with a full swarm, not a remux:{}",
            top(&after, 6)
        );
        // Soft, not a cap: the remux is still offered, further down the same list.
        assert!(
            after.iter().any(|r| r.title == before[0].title),
            "the remux is demoted, never dropped"
        );
        // Seeds decide among releases that are all enough and otherwise equal.
        let bucket_of_pick = |r: &&TorrentResult| {
            resolution_tier(&r.title) == 3
                && is_enough(r, secs)
                && language_fit_bucket(&r.title, Some("en"))
                    == language_fit_bucket(&pick.title, Some("en"))
                && has_dolby_vision_in_title(&r.title) == has_dolby_vision_in_title(&pick.title)
        };
        let best_seeded = after.iter().filter(bucket_of_pick).map(|r| r.seeds).max();
        assert_eq!(Some(pick.seeds), best_seeded, "{}", top(&after, 6));

        // A thin "4K" is still starved: the floor moved its yardstick, it did not go.
        let thin = after
            .iter()
            .position(|r| resolution_tier(&r.title) == 3 && gb(r) < 8.0 && gb(r) > 0.0)
            .expect("the recorded list holds a sub-8 GB 2160p");
        let first_1080p = after
            .iter()
            .position(|r| resolution_tier(&r.title) == 0)
            .unwrap();
        assert!(
            thin > first_1080p,
            "a 6 Mbps 2160p ranks below 1080p: thin at {thin}, first 1080p at {first_1080p}"
        );

        // The 4K pill keeps the old behaviour: fattest first, no ceiling.
        let forced = ranked(
            project_hail_mary(),
            native(QualityPref::ForceUhd, Some(PROJECT_HAIL_MARY_MIN)),
        );
        assert!(
            gb(&forced[0]) > 70.0,
            "asking for 4K outright still yields the fattest one:{}",
            top(&forced, 4)
        );

        // Saver is untouched by the runtime either way.
        let saver_a = ranked(project_hail_mary(), native(QualityPref::Saver, None));
        let saver_b = ranked(
            project_hail_mary(),
            native(QualityPref::Saver, Some(PROJECT_HAIL_MARY_MIN)),
        );
        assert_eq!(saver_a[0].title, saver_b[0].title);
    }

    /// Torrentio's list for Blade Runner 2049, recorded 2026-10-04 (68 streams,
    /// `infoHash` removed). The film runs 164 minutes.
    const F_TORRENTIO_BLADE_RUNNER_2049: &str =
        include_str!("../tests/fixtures/torrentio/blade_runner_2049.json");

    /// 2026-10-04: with the ceiling alone, every sufficient copy tied on size and
    /// seeds chose between them, so the 77.97 GB remux (211 seeds) led over the
    /// 22.2 GB encode (6 seeds). "Prefer the smaller of two good-enough copies."
    #[test]
    fn test_a_lean_sufficient_copy_leads_over_a_fat_one_whatever_their_seeds() {
        let resp: Value = serde_json::from_str(F_TORRENTIO_BLADE_RUNNER_2049).unwrap();
        let list =
            filter_results_by_show_title(torrent_results_from_streams(&resp), "Blade Runner 2049");
        let native = |pref| RankOpts {
            transcoding: false,
            original_language: Some("en"),
            pref,
            runtime_min: Some(164),
        };
        let secs = 164.0 * 60.0;
        let r = ranked(list.clone(), native(QualityPref::Auto));
        let pick = &r[0];
        assert_eq!(resolution_tier(&pick.title), 3, "{}", top(&r, 6));
        assert!(is_enough(pick, secs), "{}", top(&r, 6));
        assert!(
            gb(pick) < 30.0,
            "a sufficient 4K a third of the remux's size leads:{}",
            top(&r, 6)
        );
        // The remux is next in line, not gone: it is what the race and the walk
        // reach if the lean copy's thin swarm delivers nothing.
        let remux = r
            .iter()
            .position(|x| x.title.to_lowercase().contains("remux") && gb(x) > 70.0)
            .expect("the remux stays in the list");
        assert!(remux > 0 && remux < 8, "remux at {remux}:{}", top(&r, 8));
        assert!(
            r[remux].seeds > pick.seeds,
            "and it IS the better-seeded one"
        );

        // Within one group, nothing fat precedes anything lean.
        let group: Vec<&TorrentResult> = r
            .iter()
            .filter(|x| {
                resolution_tier(&x.title) == 3
                    && is_enough(x, secs)
                    && !x.plays_only_by_hand()
                    && x.file_index.is_some()
                    && language_fit_bucket(&x.title, Some("en")) == 0
            })
            .collect();
        let smallest = group.iter().map(|x| gb(x)).fold(f64::MAX, f64::min);
        let first_fat = group.iter().position(|x| gb(x) > smallest * LEAN_FACTOR);
        let last_lean = group.iter().rposition(|x| gb(x) <= smallest * LEAN_FACTOR);
        if let (Some(fat), Some(lean)) = (first_fat, last_lean) {
            assert!(
                lean < fat,
                "a fat copy at {fat} precedes a lean one at {lean}"
            );
        }

        // The 4K pill is still the way to the fattest.
        let forced = ranked(list, native(QualityPref::ForceUhd));
        assert!(gb(&forced[0]) > 70.0, "{}", top(&forced, 4));
    }

    /// The transcoding target gets the same ceiling at 1080p: the pick must be a
    /// 1080p that is enough, and no longer simply the largest file.
    #[test]
    fn test_enough_bitrate_ceiling_on_the_transcoding_target() {
        let secs = f64::from(PROJECT_HAIL_MARY_MIN) * 60.0;
        let r = ranked(
            project_hail_mary(),
            RankOpts {
                transcoding: true,
                original_language: Some("en"),
                pref: QualityPref::Auto,
                runtime_min: Some(PROJECT_HAIL_MARY_MIN),
            },
        );
        assert_eq!(resolution_tier(&r[0].title), 0, "{}", top(&r, 5));
        assert!(is_enough(&r[0], secs), "{}", top(&r, 5));
        let fattest_1080p = r
            .iter()
            .filter(|x| resolution_tier(&x.title) == 0)
            .map(gb)
            .fold(0.0, f64::max);
        assert!(
            gb(&r[0]) < fattest_1080p,
            "the largest 1080p ({fattest_1080p:.1} GB) no longer wins for being largest:{}",
            top(&r, 5)
        );
    }

    /// The levels themselves, on the real releases they were set against.
    #[test]
    fn test_is_enough_on_recorded_releases() {
        let secs = f64::from(PROJECT_HAIL_MARY_MIN) * 60.0;
        let all = project_hail_mary();
        let find = |needle: &str| {
            all.iter()
                .find(|r| r.title.contains(needle))
                .unwrap_or_else(|| panic!("{needle} is in the recorded list"))
        };
        // 23.33 GB HEVC 2160p, 19.9 Mbps: a streaming copy. Enough.
        assert!(is_enough(
            find("2160p.WEB-DL.DDP5.1.Atmos.H.265-RDNYB"),
            secs
        ));
        // 27.59 GB HEVC 2160p HDR, 23.6 Mbps. Enough.
        assert!(is_enough(find("PROPER.HDR.2160p.WEB.h265-GRACE"), secs));
        // 9.1 GB H.264 1080p, 7.7 Mbps: watchable, short of the level.
        assert!(!is_enough(find("1080p WEB AC3 H264-DJT"), secs));
        // Half the runtime doubles every bitrate: the same file then is enough.
        assert!(is_enough(find("1080p WEB AC3 H264-DJT"), secs / 2.0));
        // No resolution in the name, no judgement.
        let mut bare = find("1080p WEB AC3 H264-DJT").clone();
        bare.title = "Project Hail Mary.mkv".into();
        assert!(!is_enough(&bare, secs));

        // The yardstick: capped, so a streaming-grade 4K is no longer "starved".
        let grace = find("PROPER.HDR.2160p.WEB.h265-GRACE");
        assert!(
            is_starved_4k(grace, best_1080p_bytes_per_pixel(&all, None)),
            "against the fattest 1080p in the list it was"
        );
        assert!(!is_starved_4k(
            grace,
            best_1080p_bytes_per_pixel(&all, Some(secs))
        ));
    }

    /// Real release names. The seven cam-class copies are from the recorded
    /// Project Hail Mary list. The five `Cam.2018` names are every release
    /// Torrentio listed for the 2018 film "Cam" on 2026-10-04, each of which
    /// Torrentio's own quality label calls `CAM` — the reason that label is not
    /// what this reads.
    #[test]
    fn test_is_cam_source_reads_the_source_tag_and_not_the_title() {
        for cam in [
            "Project.Hail.Mary.2026.1080p.TELESYNC.HC.x264-SyncUP.mkv",
            "Project.Hail.Mary.2025.1080p.hdts.h264.Dual YG.mkv",
            "Project.Hail.Mary.2026.1080p.TELESYNC.V2.x264-SyncUP.mkv",
            "Project.Hail.Mary.2026.1080p.TELESYNC.x264.ENG HIN TAM TEL-EaZy.mkv",
            "Project.Hail.Mary.2025.1080p.HDTS-v2.h264.Dual YG.mkv",
            "Project.Hail.Mary.2026.1080p.CAMRip.Dublado.Official.mkv",
            "Project.Hail.Mary.2026.1080p.CAMRip.LAT.ENG.DUB.1XBET.mp4",
        ] {
            assert!(is_cam_source(cam), "a cam-class copy: {cam}");
        }
        for real in [
            // A film whose TITLE is a source tag.
            "Cam.2018.1080p.WEBRip.x264-[YTS.AM].mp4",
            "Cam.2018.720p.WEBRip.x264-[YTS.AM].mp4",
            "Cam.2018.WEB-DL.1080p.mkv",
            "Cam.2018.1080p.NF.WEB-DL.DD5.1.H264-CMRG.mkv",
            "Cam.2018.720p.WebRip.x264-[MoviesFD].mkv",
            // Ordinary releases from the recorded list.
            "Project.Hail.Mary.2026.2160p.WEB-DL.DDP5.1.Atmos.H.265-RDNYB.mkv",
            "Project.Hail.Mary.2026.1080p.BluRay.x264-ZoroSenpai_EniaHD.mkv",
            "Project.Hail.Mary.2026.Hybrid.2160p.UHD.Blu-ray.Remux.DV.HDR10P.HEVC.TrueHD.Atmos.7.1-CiNEPHiLES.mkv",
        ] {
            assert!(!is_cam_source(real), "a real source: {real}");
        }
        // Constructed, no recorded instance to copy: a transport-stream capture,
        // whose extension is the same two letters as the telesync tag.
        assert!(!is_cam_source("Some.Show.S01E01.1080p.HDTV.H264-GRP.ts"));
        assert!(is_cam_source("Some.Film.2026.TS.x264-GRP.mkv"));
        // A token that merely contains one is not one.
        assert!(!is_cam_source(
            "Some.Film.2026.1080p.BluRay.DTS.x264-GRP.mkv"
        ));
        // Neither a year nor a resolution: nothing says where the title ends.
        assert!(!is_cam_source("Cam.mkv"));
    }

    /// 2026-10-04: three `1080p.TELESYNC` copies sat at ranks 9, 10 and 13 of 40 on
    /// the Chromecast list, above every genuine copy smaller than they were.
    #[test]
    fn test_cam_copies_rank_below_every_playable_real_source_and_stay_listed() {
        for transcoding in [true, false] {
            let r = ranked(
                project_hail_mary(),
                RankOpts {
                    transcoding,
                    original_language: Some("en"),
                    pref: QualityPref::Auto,
                    runtime_min: Some(PROJECT_HAIL_MARY_MIN),
                },
            );
            let cams: Vec<usize> = (0..r.len())
                .filter(|&i| is_cam_source(&r[i].title))
                .collect();
            assert_eq!(cams.len(), 7, "demoted, never dropped");
            assert!(
                r.iter().all(|x| x.cam == is_cam_source(&x.title)),
                "the ranker writes the flag the remote reads"
            );
            // A real source that can actually play: addressable, and not behind
            // the Dolby Vision wall: all DV on the transcoding target, and since
            // 2026-11-07 profile 5 on the native one too (VLC shows it green).
            let last_playable_real = (0..r.len())
                .filter(|&i| {
                    !is_cam_source(&r[i].title)
                        && r[i].file_index.is_some()
                        && !(transcoding && has_dolby_vision_in_title(&r[i].title))
                        && !r[i].dolby_vision_p5
                })
                .max()
                .unwrap();
            assert!(
                last_playable_real < cams[0],
                "transcoding={transcoding}: a cam at {} outranks a real source at {last_playable_real}",
                cams[0]
            );
        }
    }

    /// Real release names throughout. The two Street Fighter names are everything
    /// Torrentio listed under the unreleased 2026 film on 2026-10-04. The others
    /// are from its lists for films that carry a number in the title, which is
    /// where a naive year check goes wrong.
    #[test]
    fn test_release_year_mismatch_finds_another_film_and_spares_numbered_titles() {
        // The 1994 film, listed under the 2026 one.
        assert_eq!(
            release_year_mismatch(
                "Uliczny wojownik-Street Fighter 1994 [HLG HDR SDR] [1080p.BluRay.H264.AC3..5.1.AS76-FT] [Lektor PL] [Alusia].mkv",
                "Street Fighter",
                2026
            ),
            Some(1994)
        );
        // A release that names the right year is not judged on the year, whatever
        // else is wrong with it. (This one is why an unreleased film is not
        // searched at all: the year check cannot catch a fake.)
        assert_eq!(
            release_year_mismatch(
                "STREET FIGHTER (2026) Official Full Movie Vidyut Jammwal New Blockbuster Action Movie (640x360).mp4",
                "Street Fighter",
                2026
            ),
            None
        );
        // One year out is the same film: these telesyncs say 2025 for a 2026 film.
        assert_eq!(
            release_year_mismatch(
                "Project.Hail.Mary.2025.1080p.hdts.h264.Dual YG.mkv",
                "Project Hail Mary",
                2026
            ),
            None
        );
        // A year that is part of the TITLE is not the release year. The last two
        // name no release year at all, so there is nothing to judge.
        for (release, title, year) in [
            (
                "Blade.Runner.2049.2017.1080p.BluRay.x264-SPARKS.mkv",
                "Blade Runner 2049",
                2017,
            ),
            (
                "Blade Runner (2017) 2049 1080p Surround.mp4",
                "Blade Runner 2049",
                2017,
            ),
            (
                "Wonder.Woman.1984.2020.1080p.BluRay.x264.AAC5.1-[YTS.MX].mp4",
                "Wonder Woman 1984",
                2020,
            ),
            (
                "2001.A.Space.Odyssey.1968.1080p.BluRay.x264-[YTS.AM].mp4",
                "2001: A Space Odyssey",
                1968,
            ),
            ("1917.2019.720p.BluRay.x264.AAC.mp4", "1917", 2019),
            (
                "Blade Runner 2049.HDRip.XviD.AC3-EVO.avi",
                "Blade Runner 2049",
                2017,
            ),
            ("Wonder Woman 1984 4K.mkv", "Wonder Woman 1984", 2020),
        ] {
            assert_eq!(
                release_year_mismatch(release, title, year),
                None,
                "{release}"
            );
        }
        // The film's year, from TMDB's date.
        assert_eq!(film_year(Some("2026-10-13")), Some(2026));
        assert_eq!(film_year(Some("")), None);
        assert_eq!(film_year(None), None);
    }

    /// A release of another film sinks below everything, a cam included, and is
    /// one of the results that never plays by itself. The third name is the real
    /// one; the first two are CONSTRUCTED, because the 2026 film has no releases
    /// to copy yet.
    #[test]
    fn test_another_film_ranks_last_and_plays_only_by_hand() {
        let mut list = vec![
            make_sized(1, "Street.Fighter.2026.1080p.TELESYNC.x264-GRP.mkv", 900, "3 GB"),
            make_sized(2, "Street.Fighter.2026.720p.WEB-DL.x264-GRP.mkv", 3, "1 GB"),
            make_sized(3, "Uliczny wojownik-Street Fighter 1994 [HLG HDR SDR] [1080p.BluRay.H264.AC3..5.1.AS76-FT] [Lektor PL] [Alusia].mkv", 5000, "9 GB"),
        ];
        for r in list.iter_mut() {
            r.other_year = release_year_mismatch(&r.title, "Street Fighter", 2026);
        }
        for transcoding in [true, false] {
            let r = ranked(
                list.clone(),
                RankOpts {
                    transcoding,
                    original_language: Some("en"),
                    pref: QualityPref::Auto,
                    runtime_min: Some(120),
                },
            );
            let order: Vec<&str> = r
                .iter()
                .map(|x| {
                    if x.other_year.is_some() {
                        "other film"
                    } else if x.cam {
                        "cam"
                    } else {
                        "real"
                    }
                })
                .collect();
            assert_eq!(
                order,
                ["real", "cam", "other film"],
                "transcoding={transcoding}"
            );
            assert!(!r[0].plays_only_by_hand());
            assert!(r[1].plays_only_by_hand() && r[2].plays_only_by_hand());
        }
    }

    #[test]
    fn test_plausible_runtime() {
        assert_eq!(plausible_runtime_min(Some(157)), Some(157));
        assert_eq!(plausible_runtime_min(Some(0)), None, "TMDB's 'unknown'");
        assert_eq!(plausible_runtime_min(Some(4)), None);
        assert_eq!(plausible_runtime_min(Some(6000)), None);
        assert_eq!(plausible_runtime_min(None), None);
    }

    #[test]
    fn test_comparator_is_a_strict_total_order_across_the_whole_seed_range() {
        // Removing a term from a multi-tier comparator is exactly where a
        // non-transitive ordering gets introduced, and `sort_by` gives no
        // diagnostic when the property breaks — the symptom is a ranking that
        // changes with the INPUT ORDER, which reads as a scoring bug and is not
        // one. So: a grid varying every axis the ranker reads, seed counts from 1
        // to 5000 included, checked exhaustively against the three laws.
        let mut grid = Vec::new();
        let mut id = 0u32;
        for res in ["2160p", "1080p", "720p", "480p"] {
            for codec in ["x264", "x265"] {
                for (seeds, size) in [(1u32, "9 GB"), (40, "4 GB"), (5000, "1.2 GB")] {
                    // Addressability (tier 0) is an axis the comparator reads, so
                    // it belongs in the grid — the test's whole claim is that
                    // EVERY axis is covered, and a tier added without widening
                    // this would be asserted over by a fixture that never
                    // exercises it.
                    for file_index in [Some(0u32), None] {
                        // The source tag (tier 2) is an axis too, since 2026-10-04.
                        for source in ["WEB", "TELESYNC"] {
                            // And the dub tier, since 2026-10-06.
                            for language in ["", ".RUS"] {
                                id += 1;
                                let mut r = make_sized(
                                    id as usize,
                                    &format!(
                                        "Show.S01E01.{res}.{source}{language}.{codec}-Grp.mkv"
                                    ),
                                    seeds,
                                    size,
                                );
                                r.file_index = file_index;
                                grid.push(r);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(grid.len(), 192);

        // The yardsticks come from the whole SET, so the context is built once —
        // comparing a pair in isolation would judge it against a different
        // best-1080p than the real sort does.
        //
        // BOTH targets, since 2026-10-03. This ran the native target alone until
        // then, which is the one target where the codec tier is skipped, and the
        // codec tier was the non-transitive one. Every search ranks for the
        // transcoding target first, so the half left out was the half in use.
        for transcoding in [true, false] {
            // 50 minutes puts the grid's 1.2, 4 and 9 GB on both sides of the
            // ceiling at every resolution, so the tier is genuinely exercised.
            for runtime_min in [None, Some(50)] {
                let ctx = RankCtx::for_set(
                    &grid,
                    RankOpts {
                        transcoding,
                        original_language: Some("en"),
                        pref: QualityPref::Auto,
                        runtime_min,
                    },
                );
                assert_strict_total_order(
                    &grid,
                    &ctx,
                    &format!("grid transcoding={transcoding} runtime={runtime_min:?}"),
                );
            }
        }
        let ctx = RankCtx::for_set(
            &grid,
            RankOpts {
                transcoding: false,
                original_language: Some("en"),
                pref: QualityPref::Auto,
                runtime_min: None,
            },
        );

        // And the sort is order-independent in fact, not only in theory. Equality
        // is the subtlety: two releases the ranker cannot separate stay in input
        // order under a stable sort, so reversing the input legitimately swaps
        // them. The property that must hold is that position i of one sort is
        // EQUIVALENT to position i of the other, not identical to it.
        let mut forward = grid.clone();
        rank_results_mut_prefer(&mut forward, false, Some("en"));
        let mut backward = grid.clone();
        backward.reverse();
        rank_results_mut_prefer(&mut backward, false, Some("en"));
        for (f, b) in forward.iter().zip(backward.iter()) {
            assert!(
                rank_cmp(f, b, &ctx).is_eq(),
                "reversing the input moved {:?} past {:?}",
                f.title,
                b.title
            );
        }
    }

    #[test]
    fn test_resolution_ordering_is_identical_at_every_seed_count() {
        // The property the seed bar's removal is FOR: a resolution's rank must not
        // depend on how full its swarm looks. Same four releases, six swarm sizes
        // spanning a dead source to a blockbuster; the order must never move.
        for seeds in [1u32, 3, 19, 20, 49, 50, 900] {
            let mut r = vec![
                make_sized(1, "Show.S01E01.480p.WEB.x264-Grp.mkv", seeds, "2 GB"),
                make_sized(2, "Show.S01E01.720p.WEB.x264-Grp.mkv", seeds, "2 GB"),
                make_sized(3, "Show.S01E01.1080p.WEB.x264-Grp.mkv", seeds, "2 GB"),
                make_sized(4, "Show.S01E01.2160p.WEB.x265-Grp.mkv", seeds, "12 GB"),
            ];
            rank_results_mut_prefer(&mut r, false, Some("en"));
            // NOT by `id` — the ranker rewrites that field to the rank position,
            // so an id assertion passes trivially and proves nothing.
            let order: Vec<&str> = r
                .iter()
                .map(|x| {
                    ["2160p", "1080p", "720p", "480p"]
                        .into_iter()
                        .find(|res| x.title.contains(res))
                        .unwrap()
                })
                .collect();
            assert_eq!(
                order,
                vec!["2160p", "1080p", "720p", "480p"],
                "seed count {seeds} changed the resolution order"
            );
        }
    }

    #[test]
    fn test_the_starvation_floor_survives_the_seed_bar_removal() {
        // The one thing that may still push a 4K down is bytes-per-pixel, because
        // that is a judgement about PICTURE rather than a guess about delivery.
        // A 5000-seed starved 4K still loses to a fat 1080p; a 1-seed healthy 4K
        // still wins. Seeds move neither verdict.
        // Sizes updated 2026-09-13 when the floor learned about codec efficiency: at
        // 1.7x, 8 GB of HEVC is no longer starved against a 5.09 GB H.264 1080p, and it
        // should not be. The test is about SEEDS not moving the verdict, so the fixture
        // moves to sizes that still straddle the floor under the corrected comparison.
        let fat_1080p = make_sized(1, "Show.S01E01.1080p.WEB.x264-Grp.mkv", 40, "5.09 GB");
        let starved_4k = make_sized(2, "Show.S01E01.2160p.WEB.x265-Grp.mkv", 5000, "4 GB");
        let healthy_4k = make_sized(3, "Show.S01E01.2160p.WEB.x265-Grp.mkv", 1, "24 GB");

        let mut a = vec![fat_1080p.clone(), starved_4k];
        rank_results_mut_prefer(&mut a, false, Some("en"));
        assert!(
            a[0].title.contains("1080p"),
            "a starved 4K loses however full its swarm is; got {:?}",
            a[0].title
        );

        let mut b = vec![fat_1080p, healthy_4k];
        rank_results_mut_prefer(&mut b, false, Some("en"));
        assert!(
            b[0].title.contains("2160p"),
            "a healthy 4K wins however empty its swarm is; got {:?}",
            b[0].title
        );
    }

    #[test]
    fn test_seeds_no_longer_demote_a_resolution_but_still_break_a_tie() {
        // SUPERSEDED 2026-09-06. This asserted that a 10-seed 1080p must lose to
        // a 500-seed 720p, on the reasoning that "the dead 1080p would stall
        // mid-download". That is a PREDICTION about delivery, and spela measures
        // delivery: it races candidates below the race threshold, gates on a
        // stalled start, and rotates past three dead sources. A thin swarm is now
        // allowed to prove itself, and the cost of it failing is bounded and
        // visible rather than a resolution silently withheld.
        let mut results = vec![
            make_result(1, "Movie.720p.H264.FLUX.mkv", 500, Some(0)),
            make_result(2, "Movie.1080p.H264.FLUX.mkv", 10, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "resolution decides; ten seeds is not an exclusion. Got: {:?}",
            results[0].title
        );

        // Seeds still PREFER. Equal on resolution, codec, size and language, the
        // fuller swarm wins — which is the half of the old behaviour worth keeping.
        let mut tie = vec![
            make_result(1, "Movie.1080p.H264.FLUX.mkv", 10, Some(0)),
            make_result(2, "Movie.1080p.H264.FLUX.mkv", 500, Some(0)),
        ];
        rank_results_mut(&mut tie);
        assert_eq!(tie[0].seeds, 500, "seeds are the final tiebreak");
    }

    #[test]
    fn test_ranking_prefers_1080p_at_exact_50_seed_threshold() {
        // Boundary: 50 seeds = the viable threshold, 1080p wins.
        let mut results = vec![
            make_result(1, "Movie.720p.H264.mkv", 200, Some(0)),
            make_result(2, "Movie.1080p.H264.mkv", 50, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "1080p at exact 50 seeds should still win over 720p 200. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_hevc_1080p_beats_h264_720p_v31_policy() {
        // v3.1.0 POLICY INVERSION from v3.0.0. The old tier 2 (H.264 > HEVC)
        // sat above tier 4 (resolution), so 720p H.264 won over 1080p HEVC.
        // v3.1.0 swaps them: resolution is tier 3, codec is tier 4. The
        // reasoning: HEVC → H.264 transcode on the server's GTX 1650 at 1080p
        // runs at ~6x realtime (fast enough to absorb the cold-start cost),
        // so the quality benefit of 1080p HEVC beats the insta-play benefit
        // of 720p H.264 on a 1080p TV.
        let mut results = vec![
            make_result(1, "Movie.720p.H264.FLUX.mkv", 500, Some(0)),
            make_result(2, "Movie.1080p.HEVC.x265.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "v3.1.0: HEVC 1080p (100 seeds) must beat H.264 720p (500 seeds) — resolution tier 3 now dominates codec tier 4. Got: {:?}",
            results[0].title
        );
        assert!(
            results[0].title.contains("HEVC") || results[0].title.contains("x265"),
            "Got wrong release: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_1080p_h264_beats_2160p_h264_v31_policy() {
        // v3.1.0: 2160p is demoted to tier 3 rank 3 (below 1080p, 720p,
        // 480p) because the house TVs max at 1080p native. A 1080p H.264
        // release with 100 seeds must beat a 2160p H.264 release with
        // 500 seeds because 2160p is wasted on a 1080p display AND the
        // 4K transcode is unnecessarily heavy.
        let mut results = vec![
            make_result(1, "Movie.2160p.H264.mkv", 500, Some(0)),
            make_result(2, "Movie.1080p.H264.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "v3.1.0: 1080p H.264 (100 seeds) must beat 2160p H.264 (500 seeds) — 2160p demoted below 1080p. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_2160p_demoted_below_720p() {
        // v3.1.0: 2160p is dead-last, so even 720p outranks it when both
        // are viable. Scenario: user has 2160p HEVC 1000 seeds AND 720p
        // HEVC 100 seeds. Both are non-DV, both HEVC (tier 4 ties). Tier 3
        // says 720p (1) < 2160p (3) → 720p wins.
        let mut results = vec![
            make_result(1, "Movie.2160p.HEVC.x265.mkv", 1000, Some(0)),
            make_result(2, "Movie.720p.HEVC.x265.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("720p"),
            "v3.1.0: 720p should beat 2160p (same codec class, 2160p demoted). Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_2160p_demoted_below_480p() {
        // v3.1.0 aggressive policy: 2160p sits BELOW even 480p because
        // 2160p's only virtue is pixel count which the TV discards, plus
        // it costs 3x more transcode effort. A 480p at 100 seeds beats
        // a 2160p at 1000 seeds. Safe because 2160p is usually HEVC and
        // often DV — this test forces a non-DV same-codec case to isolate
        // the resolution tier behavior.
        let mut results = vec![
            make_result(1, "Movie.2160p.x264.mkv", 1000, Some(0)),
            make_result(2, "Movie.480p.x264.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("480p"),
            "v3.1.0: 480p must outrank 2160p — same codec, 2160p demoted to last. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_dv_gate_fires_before_resolution_tier() {
        // v3.1.0 tier 2 is non-DV > DV (promoted from v3.0.0 tier 3). This
        // MUST fire before the resolution tier (3), so a DV 1080p with
        // 500 seeds still loses to a non-DV 720p with 100 seeds — because
        // DV is a hard GPU incompatibility on the GTX 1650, not a quality
        // preference. If the tier order were reversed (resolution first),
        // we'd pick the DV 1080p and the transcode would collapse to
        // 0.937x realtime. This test pins the ordering explicitly.
        let mut results = vec![
            make_result(1, "Movie.1080p.DV.HDR.HEVC.mkv", 500, Some(0)),
            make_result(2, "Movie.720p.HEVC.x265.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("720p"),
            "DV gate (tier 2) must fire before resolution preference (tier 3). Got: {:?}",
            results[0].title
        );
        assert!(
            !results[0].title.contains("DV"),
            "DV release should never win against a non-DV alternative. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_same_resolution_h264_beats_hevc_as_tiebreak() {
        // Within the same resolution bucket, tier 4 (H.264 > HEVC) is still
        // meaningful — 1080p H.264 plays instantly, 1080p HEVC transcodes.
        // Both releases must be at the same resolution for tier 4 to fire
        // (otherwise tier 3 picks higher res first).
        let mut results = vec![
            make_result(1, "Movie.1080p.HEVC.x265.mkv", 500, Some(0)),
            make_result(2, "Movie.1080p.H264.FLUX.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("H264") || results[0].title.contains("x264"),
            "H.264 should win tiebreak against HEVC at same resolution (insta-play). Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_1080p_h264_beats_2160p_hevc_with_viable_seeds() {
        // Another tier-2-over-tier-4 case: a viable H.264 1080p wins
        // against a well-seeded HEVC 2160p because tier 2 insta-play.
        let mut results = vec![
            make_result(1, "Movie.2160p.HEVC.x265.mkv", 1000, Some(0)),
            make_result(2, "Movie.1080p.H264.FLUX.mkv", 200, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("H264") || results[0].title.contains("H 264"),
            "1080p H.264 must beat 2160p HEVC — H.264 insta-play wins over higher res + HEVC transcode. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_prefers_720p_over_480p_with_viable_seeds() {
        let mut results = vec![
            make_result(1, "Movie.480p.x264.mkv", 1000, Some(0)),
            make_result(2, "Movie.720p.x264.mkv", 100, Some(0)),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("720p"),
            "720p (100 seeds) should beat 480p (1000 seeds) — resolution tier wins. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_s05e03_live_fixture_1080p_wins() {
        // Exact fixture from the Apr 15 evening live search. Before the
        // resolution tier, the 720p FLUX at 734 seeds ranked #1, and
        // Fredrik had to manually pick result #4. Post-fix, the 1080p
        // FLUX at 513 seeds ranks #1 and Ruby's default `spela play 1`
        // gets 1080p automatically.
        let mut results = vec![
            make_result(
                1,
                "The Boys S05E03 Every One of You Sons of Bitches 720p AMZN WEB-DL DDP5 1 Atmos H 264-FLUX[EZTVx.to].mkv",
                734,
                Some(0),
            ),
            make_result(
                2,
                "The.Boys.S05E03.480p.x264-mSD[EZTVx.to].mkv",
                573,
                Some(0),
            ),
            make_result(
                3,
                "The Boys S05E03 Every One of You Sons of Bitches 1080p AMZN WEB-DL DDP5 1 Atmos H 264-FLUX[EZTVx.to].mkv",
                513,
                Some(0),
            ),
            make_result(
                4,
                "The.Boys.S05E03.MULTi.1080p.AMZN.WEB-DL.H264.DDP5.1.Atmos-K83.mkv",
                68,
                Some(0),
            ),
            make_result(
                5,
                "The.Boys.S05E03.MULTi.720p.AMZN.WEB-DL.H264.DDP5.1.Atmos-K83.mkv",
                56,
                Some(0),
            ),
        ];
        rank_results_mut(&mut results);
        assert!(
            results[0].title.contains("1080p"),
            "Apr 15 S05E03 live fixture: 1080p must rank first post-tier-4. Got: {:?}",
            results[0].title
        );
        // The primary FLUX 1080p (513 seeds) should beat the MULTi 1080p
        // (68 seeds) on the seed tiebreak within same resolution.
        assert!(
            results[0].title.contains("FLUX"),
            "Within the 1080p bucket, FLUX (513) beats MULTi (68) on seeds. Got: {:?}",
            results[0].title
        );
    }

    #[test]
    fn test_ranking_playweb_space_separated_codecs_apr15() {
        // Apr 15, 2026 regression scenario: the live `spela search 'The Boys'
        // --season 5 --episode 2` returned three results, all playWEB-style:
        //   #1: "The Boys S05E02 Teenage Kix 2160p AMZN WEB-DL DDP5 1 Atmos H 265-playWEB.mkv" (674 seeds)
        //   #2: "The.Boys.S05E02.FRENCH.WEBRip.x264.mp4" (609 seeds)
        //   #3: "The Boys S05E02 Teenage Kix 1080p AMZN WEB-DL DDP5 1 Atmos H 264-playWEB.mkv" (seeds?)
        //
        // The 2160p HEVC release was ranked #1 even though the Apr 15 4-tier
        // ranker says H.264 > HEVC. Root cause: `is_hevc_from_title` missed
        // the "H 265" variant (space between letter and number) and treated
        // the 4K release as H.264. Fixed by normalizing separators between
        // the codec family letter and version number. This integration-level
        // test pins the fix by running the actual ranker sort over the
        // actual release titles from the incident.
        let mut results = vec![
            make_result(
                1,
                "The Boys S05E02 Teenage Kix 2160p AMZN WEB-DL DDP5 1 Atmos H 265-playWEB.mkv",
                674,
                Some(0),
            ),
            make_result(
                2,
                "The Boys S05E02 Teenage Kix 1080p AMZN WEB-DL DDP5 1 Atmos H 264-playWEB.mkv",
                200,
                Some(0),
            ),
        ];
        rank_results_mut(&mut results);
        // v3.1.0: 1080p beats 2160p at tier 3 (1080p has 200 ≥ 50 seeds),
        // so the 1080p H 264 playWEB release wins regardless of the
        // space-separated codec tokenization. Under v3.0.0, same outcome
        // but via tier 2 (H.264 > HEVC, after the is_hevc normalization
        // fix). Both passes prove the fix.
        assert!(
            results[0].title.contains("1080p"),
            "Regression: space-separated 'H 265' bypassed the HEVC ranker tier. \
             Result 1 was {:?}, expected the 1080p H.264 release.",
            results[0].title
        );
        assert!(
            results[0].title.contains("H 264"),
            "Regression: 1080p release not ranked first, got {:?}",
            results[0].title
        );
    }

    // ============================================================
    // May 7, 2026: parse_episode_markers regression suite.
    // The May 6 "endlessly proud about streaming" Ruby loop traced
    // back to TMDB choking on `"The Boys S05E06"` — Gemini's tool
    // loop never figured out the --season/--episode flag form, so
    // every retry hit empty results. Pre-parsing the marker fixes
    // it for every shape the LLM might emit.
    // ============================================================

    #[test]
    fn parse_markers_canonical_sxxexx() {
        let (q, s, e) = parse_episode_markers("The Boys S05E06");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_lowercase_sxxexx() {
        let (q, s, e) = parse_episode_markers("the boys s05e06");
        assert_eq!(q, "the boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_one_digit_each() {
        let (q, s, e) = parse_episode_markers("Doctor Who S5E6");
        assert_eq!(q, "Doctor Who");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_three_digit_episode() {
        // Some long-running TV runs (Simpsons-class) push past 99 episodes/season.
        let (q, s, e) = parse_episode_markers("Long Show S01E123");
        assert_eq!(q, "Long Show");
        assert_eq!(s, Some(1));
        assert_eq!(e, Some(123));
    }

    #[test]
    fn parse_markers_nxm_form() {
        let (q, s, e) = parse_episode_markers("The Boys 5x06");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_verbal_both() {
        let (q, s, e) = parse_episode_markers("The Boys season 5 episode 6");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_verbal_with_and() {
        let (q, s, e) = parse_episode_markers("The Boys season 5 and episode 6");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_verbal_capitalized() {
        let (q, s, e) = parse_episode_markers("The Boys Season 5 Episode 6");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_verbal_season_only() {
        let (q, s, e) = parse_episode_markers("The Boys season 5");
        assert_eq!(q, "The Boys");
        assert_eq!(s, Some(5));
        assert_eq!(e, None);
    }

    #[test]
    fn parse_markers_verbal_episode_only() {
        // Rare but harmless — e.g. someone with a search context already on a show.
        let (q, _s, e) = parse_episode_markers("Pilot episode 1");
        // We don't try to be smart about whether "Pilot" should remain;
        // the cleaned query just has "episode 1" stripped.
        assert!(q.contains("Pilot"));
        assert_eq!(e, Some(1));
    }

    #[test]
    fn parse_markers_no_marker_passthrough() {
        let (q, s, e) = parse_episode_markers("The Boys");
        assert_eq!(q, "The Boys");
        assert_eq!(s, None);
        assert_eq!(e, None);
    }

    #[test]
    fn unspecified_tv_search_defaults_to_first_episode() {
        assert_eq!(
            episode_to_search(None, None, TvEpisodeIntent::None, None),
            (1, 1)
        );
    }

    #[test]
    fn season_only_search_defaults_to_first_episode_of_that_season() {
        assert_eq!(
            episode_to_search(Some(2), None, TvEpisodeIntent::None, None),
            (2, 1)
        );
    }

    #[test]
    fn episode_only_search_defaults_to_first_season() {
        assert_eq!(
            episode_to_search(None, Some(3), TvEpisodeIntent::None, None),
            (1, 3)
        );
    }

    #[test]
    fn parse_tv_intent_latest_episode() {
        let (q, intent) = parse_tv_episode_intent("Pantheon latest");
        assert_eq!(q, "Pantheon");
        assert_eq!(intent, TvEpisodeIntent::LatestEpisode);

        let (q, intent) = parse_tv_episode_intent("Pantheon newest episode");
        assert_eq!(q, "Pantheon");
        assert_eq!(intent, TvEpisodeIntent::LatestEpisode);
    }

    #[test]
    fn parse_tv_intent_latest_season_first_episode() {
        let (q, intent) = parse_tv_episode_intent("Pantheon latest season first episode");
        assert_eq!(q, "Pantheon");
        assert_eq!(intent, TvEpisodeIntent::LatestSeasonFirstEpisode);

        let (q, intent) = parse_tv_episode_intent("Pantheon first episode of the latest season");
        assert_eq!(q, "Pantheon");
        assert_eq!(intent, TvEpisodeIntent::LatestSeasonFirstEpisode);
    }

    #[test]
    fn parse_tv_intent_first_episode() {
        let (q, intent) = parse_tv_episode_intent("Pantheon first episode");
        assert_eq!(q, "Pantheon");
        assert_eq!(intent, TvEpisodeIntent::FirstEpisode);
    }

    #[test]
    fn latest_episode_intent_uses_tmdb_last_episode_to_air() {
        let latest = EpisodeRef {
            season: 2,
            episode: 8,
            name: None,
            air_date: None,
            unaired: None,
        };
        assert_eq!(
            episode_to_search(None, None, TvEpisodeIntent::LatestEpisode, Some(&latest)),
            (2, 8)
        );
    }

    #[test]
    fn latest_season_intent_starts_latest_season() {
        let latest = EpisodeRef {
            season: 2,
            episode: 8,
            name: None,
            air_date: None,
            unaired: None,
        };
        assert_eq!(
            episode_to_search(
                None,
                None,
                TvEpisodeIntent::LatestSeasonFirstEpisode,
                Some(&latest)
            ),
            (2, 1)
        );
    }

    #[test]
    fn explicit_episode_can_combine_with_latest_season() {
        let latest = EpisodeRef {
            season: 2,
            episode: 8,
            name: None,
            air_date: None,
            unaired: None,
        };
        assert_eq!(
            episode_to_search(
                None,
                Some(3),
                TvEpisodeIntent::LatestSeasonFirstEpisode,
                Some(&latest)
            ),
            (2, 3)
        );
    }

    #[test]
    fn parse_markers_does_not_eat_codec_tokens() {
        // "1080p" / "h.264" / "H 265" / "5.1" audio MUST NOT be parsed
        // as season/episode markers. None of these contain the SxxExx
        // / NxM / verbal markers.
        let (q, s, e) = parse_episode_markers("The Boys 1080p H.264 5.1 atmos");
        assert!(
            s.is_none(),
            "False match on codec tokens: parsed season={:?}",
            s
        );
        assert!(
            e.is_none(),
            "False match on codec tokens: parsed episode={:?}",
            e
        );
        // Cleaned query may still contain the codec tokens — that's fine,
        // TMDB tolerates extra tokens (though it'll get cleaner search).
        assert!(q.contains("The Boys"));
    }

    #[test]
    fn parse_markers_does_not_eat_4k_marker() {
        // "4K" is not an episode marker. (Won't match anyway because
        // RE_NXM requires digit-x-digit, and `4K` is digit-letter.)
        let (q, s, e) = parse_episode_markers("Dune part 2 4K");
        assert!(
            s.is_none() && e.is_none(),
            "Spurious 4K parse: q={:?} s={:?} e={:?}",
            q,
            s,
            e
        );
    }

    #[test]
    fn parse_markers_zero_clamped_out() {
        // "S00E00" is the pre-air / specials marker on some sites.
        // We clamp 0 out (the API expects 1..=999); user can pass
        // explicit --season 0 if they need it.
        let (_q, s, e) = parse_episode_markers("Show S00E00");
        assert!(s.is_none(), "S00 should clamp to None, got {:?}", s);
        assert!(e.is_none(), "E00 should clamp to None, got {:?}", e);
    }

    #[test]
    fn parse_markers_strips_marker_cleanly() {
        // Cleaned query should have no orphan whitespace.
        let (q, _, _) = parse_episode_markers("The Boys  S05E06  ");
        assert_eq!(q, "The Boys");
    }

    #[test]
    fn parse_markers_marker_in_middle() {
        let (q, s, e) = parse_episode_markers("foo S05E06 bar");
        assert_eq!(q, "foo bar");
        assert_eq!(s, Some(5));
        assert_eq!(e, Some(6));
    }

    #[test]
    fn parse_markers_does_not_match_inside_word() {
        // Word-boundary check: "Bs05e06show" should NOT be parsed.
        let (_q, s, e) = parse_episode_markers("BS05E06show");
        // Note: the `\b` boundary on the left is between 'B' and 'S'
        // which IS a word boundary in Rust regex (transition between
        // alphanumeric chars is NOT a boundary, so this should NOT match).
        // Actually `B` and `S` are both alphanumeric so no boundary —
        // pattern correctly rejects.
        assert!(
            s.is_none() && e.is_none(),
            "Mid-word match: parsed season={:?} episode={:?}",
            s,
            e
        );
    }

    // ============================================================
    // 2026-06-09 TMDB short-query disambiguation tests (TODO entry R)
    // ============================================================

    #[test]
    fn extract_year_strips_parenthesised_year() {
        let (q, y) = extract_year_from_query("Spring (2014)");
        assert_eq!(y, Some(2014));
        assert_eq!(q, "Spring");
    }

    #[test]
    fn extract_year_strips_bare_year() {
        let (q, y) = extract_year_from_query("Spring 2014");
        assert_eq!(y, Some(2014));
        assert_eq!(q, "Spring");
        let (q2, y2) = extract_year_from_query("Dune 2024 Part Two");
        assert_eq!(y2, Some(2024));
        assert_eq!(q2, "Dune Part Two");
    }

    #[test]
    fn extract_year_returns_none_when_absent() {
        let (q, y) = extract_year_from_query("The Boys");
        assert_eq!(y, None);
        assert_eq!(q, "The Boys");
    }

    #[test]
    fn extract_year_rejects_out_of_range() {
        // 1899 too old, 2100 too new → not treated as a year.
        let (_, y1) = extract_year_from_query("Title 1899");
        assert_eq!(y1, None);
        let (_, y2) = extract_year_from_query("Title 2100");
        assert_eq!(y2, None);
    }

    #[test]
    fn extract_year_rejects_digit_run_inside_token() {
        // "S05E06" contains "05" and "06" but NOT a 4-digit year-shaped run
        // at a token boundary. Also "20140" should not be matched as 2014.
        let (q, y) = extract_year_from_query("S05E06");
        assert_eq!(y, None);
        assert_eq!(q, "S05E06");
        let (q2, y2) = extract_year_from_query("Movie 20140");
        assert_eq!(y2, None);
        assert_eq!(q2, "Movie 20140");
    }

    #[test]
    fn extract_year_last_match_is_the_release_year() {
        // Superseded 2026-10-04. This used to assert the FIRST match (2001, leaving
        // "A Space Odyssey 1968"), which read the film as one from 2001. A release
        // year is written after the title, so the last number is the year.
        let (q, y) = extract_year_from_query("2001 A Space Odyssey 1968");
        assert_eq!(y, Some(1968));
        assert_eq!(q, "2001 A Space Odyssey");
        // What the web remote sends for a row it knows the year of.
        let (q, y) = extract_year_from_query("Blade Runner 2049 2017");
        assert_eq!((q.as_str(), y), ("Blade Runner 2049", Some(2017)));
    }

    #[test]
    fn a_query_is_read_both_as_title_plus_year_and_as_a_whole_title() {
        assert_eq!(
            query_readings("Blade Runner 2049"),
            vec![
                ("Blade Runner".to_string(), Some(2049)),
                ("Blade Runner 2049".to_string(), None)
            ]
        );
        // Nothing but the number: it can only be a title.
        assert_eq!(query_readings("1917"), vec![("1917".to_string(), None)]);
        assert_eq!(
            query_readings("The Boys"),
            vec![("The Boys".to_string(), None)]
        );
    }

    /// Titles and years are the real films'; the candidate objects are built with
    /// this module's `fake_candidate`, as the scorer tests around it are.
    #[test]
    fn a_year_shaped_number_in_a_title_is_not_mistaken_for_a_release_year() {
        let movie = |t: &str, date: &str, votes: u64| fake_candidate(t, "movie", date, votes);
        // "Blade Runner 2049": no film called "Blade Runner" came out in 2049, so
        // the year reading finds nothing and the whole-title reading finds the film.
        let readings = query_readings("blade runner 2049");
        let found = vec![
            vec![],
            vec![
                movie("Blade Runner 2049", "2017-10-04", 13000),
                movie("Blade Runner", "1982-06-25", 14000),
            ],
        ];
        let hit = choose_tmdb_match(&readings, &found).unwrap();
        assert_eq!(hit["title"], "Blade Runner 2049");

        // "Wonder Woman 1984", when the year reading DOES find something: a film
        // whose title is the whole query still wins.
        let readings = query_readings("wonder woman 1984");
        let found = vec![
            vec![movie("Wonder Woman", "1984-01-01", 3)],
            vec![
                movie("Wonder Woman 1984", "2020-12-16", 8000),
                movie("Wonder Woman", "2017-05-30", 20000),
            ],
        ];
        let hit = choose_tmdb_match(&readings, &found).unwrap();
        assert_eq!(hit["title"], "Wonder Woman 1984");

        // "Dune 2021": no film is called that, so the year reading decides, and it
        // is what tells the 2021 film from the 1984 one.
        let readings = query_readings("dune 2021");
        let found = vec![
            vec![movie("Dune", "2021-09-15", 12000)],
            vec![
                movie("Dune", "1984-12-14", 3000),
                movie("Dune", "2021-09-15", 12000),
            ],
        ];
        let hit = choose_tmdb_match(&readings, &found).unwrap();
        assert_eq!(hit["release_date"], "2021-09-15");

        // "1917": one reading, no year filter, so the 2019 film is reachable.
        let readings = query_readings("1917");
        let found = vec![vec![
            movie("1917 Val Duchesse", "1917-01-01", 1),
            movie("1917", "2019-12-25", 12000),
        ]];
        let hit = choose_tmdb_match(&readings, &found).unwrap();
        assert_eq!(hit["release_date"], "2019-12-25");

        // Nothing anywhere: no match, which the caller reports as not found.
        assert!(choose_tmdb_match(&query_readings("zzzz 2049"), &[vec![], vec![]]).is_none());
    }

    fn fake_candidate(title: &str, media_type: &str, year: &str, votes: u64) -> serde_json::Value {
        // TMDB shape: movie uses `title` + `release_date`; tv uses `name` + `first_air_date`.
        if media_type == "tv" {
            serde_json::json!({
                "media_type": "tv",
                "name": title,
                "first_air_date": year,
                "vote_count": votes,
            })
        } else {
            serde_json::json!({
                "media_type": "movie",
                "title": title,
                "release_date": year,
                "vote_count": votes,
            })
        }
    }

    #[test]
    fn score_rewards_title_match_over_noise() {
        // The canonical TODO-entry-R fixture: query `Spring` against
        // [Send Help (2024) — high pop, no token overlap]
        // [Spring (2014) — modest pop, full token overlap].
        // Spring must score higher despite lower votes.
        let q = title_norm("Spring");
        let send_help = fake_candidate("Send Help", "movie", "2024-01-01", 5000);
        let spring = fake_candidate("Spring", "movie", "2014-01-01", 800);
        let s_help = score_tmdb_candidate(&send_help, &q, None);
        let s_spring = score_tmdb_candidate(&spring, &q, None);
        assert!(
            s_spring > s_help,
            "Spring ({}) must beat Send Help ({})",
            s_spring,
            s_help
        );
    }

    #[test]
    fn score_year_match_is_strong_signal() {
        let q = title_norm("Spring");
        // Two candidates both titled "Spring", different years.
        let spring_2014 = fake_candidate("Spring", "movie", "2014-01-01", 500);
        let spring_2020 = fake_candidate("Spring", "movie", "2020-01-01", 500);
        let s14 = score_tmdb_candidate(&spring_2014, &q, Some(2014));
        let s20 = score_tmdb_candidate(&spring_2020, &q, Some(2014));
        assert!(
            s14 > s20,
            "Exact year-match must dominate equal-title alternates: {} vs {}",
            s14,
            s20
        );
    }

    #[test]
    fn score_year_off_by_one_partial_bonus() {
        let q = title_norm("Spring");
        let spring_2014 = fake_candidate("Spring", "movie", "2014-01-01", 100);
        let spring_2015 = fake_candidate("Spring", "movie", "2015-01-01", 100);
        let spring_2020 = fake_candidate("Spring", "movie", "2020-01-01", 100);
        let s14 = score_tmdb_candidate(&spring_2014, &q, Some(2014));
        let s15 = score_tmdb_candidate(&spring_2015, &q, Some(2014));
        let s20 = score_tmdb_candidate(&spring_2020, &q, Some(2014));
        // 2014 (exact) > 2015 (±1) > 2020 (no match).
        assert!(
            s14 > s15 && s15 > s20,
            "year tiers: {} > {} > {}",
            s14,
            s15,
            s20
        );
    }

    #[test]
    fn pick_best_canonical_send_help_vs_spring() {
        // Full TODO-R regression fixture.
        let send_help = fake_candidate("Send Help", "movie", "2024-01-01", 5000);
        let spring_2014 = fake_candidate("Spring", "movie", "2014-01-01", 800);
        let candidates = vec![&send_help, &spring_2014];
        let best = pick_best_tmdb_candidate(&candidates, "Spring", None)
            .expect("Must return a confident pick");
        assert_eq!(best["title"], "Spring", "Must pick Spring, not Send Help");
    }

    #[test]
    fn pick_best_year_overrides_when_query_carries_year() {
        // Two same-titled movies — query "Spring 2014" must pick 2014.
        let spring_2014 = fake_candidate("Spring", "movie", "2014-01-01", 800);
        let spring_2020 = fake_candidate("Spring", "movie", "2020-01-01", 5000);
        let candidates = vec![&spring_2020, &spring_2014]; // pop-ordered as TMDB would
        let best = pick_best_tmdb_candidate(&candidates, "Spring", Some(2014)).unwrap();
        assert_eq!(best["release_date"], "2014-01-01");
    }

    #[test]
    fn pick_best_returns_none_when_floor_not_met() {
        // Query with no title match anywhere and no year hint → None
        // (caller falls back to first-result old behavior).
        let send_help = fake_candidate("Send Help", "movie", "2024-01-01", 5000);
        let other = fake_candidate("Random Movie", "movie", "2020-01-01", 5000);
        let candidates = vec![&send_help, &other];
        let best = pick_best_tmdb_candidate(&candidates, "Spring", None);
        assert!(
            best.is_none(),
            "No-overlap candidates must return None for caller fallback"
        );
    }

    #[test]
    fn pick_best_handles_multi_search_media_types() {
        // Multi-search returns both movie and tv. The best title-match wins
        // regardless of media_type — caller reads media_type off the winner.
        let news_movie = fake_candidate("News at Eleven", "movie", "2024-01-01", 50);
        let the_boys_tv = fake_candidate("The Boys", "tv", "2019-07-26", 15000);
        let candidates = vec![&news_movie, &the_boys_tv];
        let best = pick_best_tmdb_candidate(&candidates, "The Boys", None).unwrap();
        assert_eq!(best["media_type"], "tv");
        assert_eq!(best["name"], "The Boys");
    }

    // ---- Real-TMDB-response fixtures (copied verbatim from the live API 2026-08-21,
    // trimmed to the fields the scorer reads — see tests/fixtures/tmdb/). These are the
    // ACTUAL collision shapes that mis-resolved: a same-named wrong-year / wrong-media /
    // superset title outranking the intended one on popularity. ----
    fn fixture_results(json_str: &str) -> Vec<Value> {
        serde_json::from_str::<Value>(json_str).expect("fixture parses")["results"]
            .as_array()
            .expect("results array")
            .clone()
    }
    fn resolve_fixture(fixture: &str, query: &str, year: Option<u32>) -> Value {
        let arr = fixture_results(fixture);
        let refs: Vec<&Value> = arr.iter().collect();
        pick_best_tmdb_candidate(&refs, query, year)
            .or_else(|| refs.first().map(|v| (**v).clone()))
            .expect("a pick")
    }
    fn picked_year(item: &Value) -> Option<String> {
        item["first_air_date"]
            .as_str()
            .or_else(|| item["release_date"].as_str())
            .and_then(|d| d.get(..4))
            .map(String::from)
    }
    fn picked_name(item: &Value) -> String {
        item["title"]
            .as_str()
            .or_else(|| item["name"].as_str())
            .unwrap_or("")
            .to_string()
    }

    const F_CURSE_TV: &str = include_str!("../tests/fixtures/tmdb/the_curse_tv.json");
    const F_CURSE_MOVIE: &str = include_str!("../tests/fixtures/tmdb/the_curse_movie.json");
    const F_SPRING: &str = include_str!("../tests/fixtures/tmdb/spring_movie.json");
    const F_BEASTS: &str = include_str!("../tests/fixtures/tmdb/the_beasts_movie.json");

    #[test]
    fn real_the_curse_2023_series_beats_2022_and_oak_island() {
        // /search/tv?query=The Curse returns "The Curse of Oak Island" (2014, huge votes)
        // FIRST, then "The Curse" (2023) and "The Curse" (2022). Year 2023 must resolve
        // the Nathan Fielder series — the actual /title-meta bug that started this.
        let best = resolve_fixture(F_CURSE_TV, "The Curse", Some(2023));
        assert_eq!(picked_name(&best), "The Curse");
        assert_eq!(picked_year(&best).as_deref(), Some("2023"));
    }

    #[test]
    fn real_the_curse_1999_movie_when_year_is_1999() {
        // Same title on the MOVIE side (buried among Pirates / Halloween / Noroi supersets)
        // → year 1999 resolves the 1999 movie.
        let best = resolve_fixture(F_CURSE_MOVIE, "The Curse", Some(1999));
        assert_eq!(picked_name(&best), "The Curse");
        assert_eq!(picked_year(&best).as_deref(), Some("1999"));
    }

    #[test]
    fn real_spring_2014_beats_spring_breakers() {
        // "Spring Breakers" (2013, huge pop) is result #1 — year 2014 must pick "Spring".
        let best = resolve_fixture(F_SPRING, "Spring", Some(2014));
        assert_eq!(picked_name(&best), "Spring");
        assert_eq!(picked_year(&best).as_deref(), Some("2014"));
    }

    #[test]
    fn real_the_beasts_2022_beats_transformers_and_fantastic_beasts() {
        // The canonical extra-word false-friend: "Transformers: Rise of the Beasts" and
        // multiple "Fantastic Beasts" fully CONTAIN the query "The Beasts" and dwarf it in
        // votes. The extra-word penalty must demote them; year 2022 seals "The Beasts".
        let best = resolve_fixture(F_BEASTS, "The Beasts", Some(2022));
        assert_eq!(picked_name(&best), "The Beasts");
        assert_eq!(picked_year(&best).as_deref(), Some("2022"));
    }

    #[test]
    fn real_the_beasts_extra_word_penalty_holds_without_year() {
        // Even with NO year hint, the extra-word penalty must keep a superset blockbuster
        // from stealing an exact-title query on popularity alone.
        let best = resolve_fixture(F_BEASTS, "The Beasts", None);
        assert_eq!(
            picked_name(&best),
            "The Beasts",
            "extra-word penalty must beat raw popularity"
        );
    }

    #[test]
    fn real_corpus_every_collision_resolves_to_the_intended_title() {
        // Corpus assertion over all real fixtures: each (query, year) resolves to a title
        // whose NORMALIZED name equals the query — no superset false-friend ever wins.
        let cases: &[(&str, &str, Option<u32>)] = &[
            (F_CURSE_TV, "The Curse", Some(2023)),
            (F_CURSE_MOVIE, "The Curse", Some(1999)),
            (F_SPRING, "Spring", Some(2014)),
            (F_BEASTS, "The Beasts", Some(2022)),
        ];
        let mut checked = 0;
        for (fx, q, yr) in cases {
            let best = resolve_fixture(fx, q, *yr);
            assert_eq!(
                title_norm(&picked_name(&best)),
                title_norm(q),
                "query {:?} mis-resolved to {:?}",
                q,
                picked_name(&best)
            );
            if let Some(y) = yr {
                assert_eq!(picked_year(&best).as_deref(), Some(y.to_string().as_str()));
            }
            checked += 1;
        }
        assert_eq!(checked, 4, "all real collision cases must be exercised");
    }
}

#[cfg(test)]
mod media_kind_tests {
    use super::{parse_media_kind, MediaKind};

    #[test]
    fn absent_params_mean_auto() {
        assert_eq!(parse_media_kind(None, None), MediaKind::Auto);
    }

    #[test]
    fn explicit_tv_wins_over_auto_detect() {
        // The bug this exists for: the web remote's TV toggle sent nothing, so an
        // explicit choice was indistinguishable from silence.
        assert_eq!(parse_media_kind(None, Some("1")), MediaKind::Tv);
    }

    #[test]
    fn movie_one_forces_movie() {
        assert_eq!(parse_media_kind(Some("1"), None), MediaKind::Movie);
    }

    #[test]
    fn movie_zero_means_not_a_movie_not_movie_mode() {
        // A presence check made `movie=0` select MOVIE, which is the opposite of what
        // any reader expects and cost a false diagnosis once already.
        assert_eq!(parse_media_kind(Some("0"), None), MediaKind::Tv);
        assert_eq!(parse_media_kind(Some("false"), None), MediaKind::Tv);
    }

    #[test]
    fn tv_wins_when_both_are_asserted() {
        assert_eq!(parse_media_kind(Some("1"), Some("1")), MediaKind::Tv);
    }

    #[test]
    fn falsy_tv_does_not_force_anything() {
        assert_eq!(parse_media_kind(None, Some("0")), MediaKind::Auto);
    }

    #[test]
    fn a_release_too_heavy_for_the_link_goes_after_the_rest() {
        let mut list: Vec<crate::search::TorrentResult> =
            ["27.4 GB", "7.01 GB", "23.62 GB", "4.7 GB"]
                .iter()
                .enumerate()
                .map(|(i, size)| {
                    serde_json::from_value(serde_json::json!({
                        "id": i + 1, "title": "x", "size": size, "seeds": 1, "quality": "x",
                        "source": "x", "info_hash": "a", "magnet": "magnet:?x"
                    }))
                    .unwrap()
                })
                .collect();
        // 57 minutes at 20 Mbps is 8.55 GB.
        crate::search::demote_heavier_than(&mut list, 20.0, 57);
        let sizes: Vec<&str> = list.iter().map(|r| r.size.as_str()).collect();
        assert_eq!(sizes, ["7.01 GB", "4.7 GB", "27.4 GB", "23.62 GB"]);
        assert_eq!(list.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
    }
}
