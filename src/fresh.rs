//! "Fresh on Rotten Tomatoes": new films and series that critics rate 90% or higher,
//! gathered by code and sorted to the owner's taste (2026-12-07, "I'd just like to not
//! have to surf around on RT for anything new and promising").
//!
//! The candidates are every recent title TMDB has votes for; their Rotten Tomatoes scores
//! and review counts come from MDBList, which spela already asks per title. Rotten Tomatoes'
//! own list pages are not read: their terms forbid it, and the site refused the server's
//! requests with 403 the first evening this ran.
//!
//! This is the pure half: what to ask for, the filters, the taste question and the
//! ordering. The requests and the endpoints live in `search.rs` and `server.rs`.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The critics' score a title needs to be listed at all.
pub const MIN_SCORE: u64 = 90;
/// Fewest reviews behind that score: 100% from six reviews is not a verdict. Series
/// collect far fewer reviews than films.
const MIN_REVIEWS_FILM: u64 = 20;
const MIN_REVIEWS_SERIES: u64 = 10;
/// A film counts as new this long after it reached streaming.
pub const FILM_WINDOW_DAYS: i64 = 90;
/// A series counts as new this long after its FIRST episode. Returning seasons of older
/// shows are left out: starting at season three is not a discovery.
pub const SERIES_WINDOW_DAYS: i64 = 180;
/// Most of each kind kept, so that dismissing one reveals the next.
pub const KEEP_PER_KIND: usize = 16;
/// A film that premiered longer ago than this is not news, whenever it reached streaming.
const FILM_PREMIERE_DAYS: i64 = 365;
/// Most pages of 20 asked of TMDB per kind, above what the filters below match today.
pub const DISCOVER_PAGES: u32 = 80;
pub const USER_AGENT: &str = "spela/3 (private media remote)";

/// What TMDB's `/discover` is asked: films that premiered in the last year, or series
/// whose first episode is in their window, with enough votes on TMDB that critics are
/// likely to have reviewed them. Asking by popularity alone would drop the small foreign
/// films, which are much of the point.
pub fn discover_filters(is_tv: bool, today: NaiveDate) -> Vec<(&'static str, String)> {
    let back = |days| (today - chrono::Duration::days(days)).to_string();
    let mut q = vec![
        ("sort_by", "popularity.desc".to_string()),
        ("include_adult", "false".to_string()),
    ];
    if is_tv {
        q.push(("first_air_date.gte", back(SERIES_WINDOW_DAYS)));
        q.push(("first_air_date.lte", today.to_string()));
        q.push(("vote_count.gte", "5".to_string()));
        // Kids, News, Reality, Soap, Talk
        q.push((
            "without_genres",
            "10762,10763,10764,10766,10767".to_string(),
        ));
    } else {
        q.push(("primary_release_date.gte", back(FILM_PREMIERE_DAYS)));
        q.push(("primary_release_date.lte", today.to_string()));
        q.push(("vote_count.gte", "10".to_string()));
    }
    q
}

/// A title whose score clears the bar.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub tmdb_id: u64,
    pub rt: u8,
    pub rt_url: String,
}

/// The titles of an MDBList batch reply with a high enough score from enough critics.
pub fn well_scored(batch: &[Value], is_tv: bool) -> Vec<Scored> {
    let min_reviews = if is_tv {
        MIN_REVIEWS_SERIES
    } else {
        MIN_REVIEWS_FILM
    };
    batch
        .iter()
        .filter_map(|title| {
            let rt = title["ratings"]
                .as_array()?
                .iter()
                .find(|r| r["source"] == "tomatoes")?;
            let score = rt["score"].as_u64()?;
            if score < MIN_SCORE || rt["votes"].as_u64().unwrap_or(0) < min_reviews {
                return None;
            }
            Some(Scored {
                tmdb_id: title["ids"]["tmdb"].as_u64()?,
                rt: u8::try_from(score).ok()?,
                rt_url: rt["url"]
                    .as_str()
                    .map(|path| format!("https://www.rottentomatoes.com{path}"))
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Has happened, and no longer ago than `days`.
pub fn within(date: NaiveDate, today: NaiveDate, days: i64) -> bool {
    let age = (today - date).num_days();
    (0..=days).contains(&age)
}

/// Kinds of programme that are never offered here, by TMDB's genre names.
pub fn is_unwanted_kind(genres: &[String]) -> bool {
    let has = |g: &str| genres.iter().any(|x| x == g);
    ["Reality", "Talk", "Soap", "News", "Kids"]
        .iter()
        .any(|g| has(g))
        // a concert film
        || (has("Documentary") && has("Music"))
}

/// One listed title, as stored and as sent to the remote.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FreshItem {
    pub tmdb_id: u64,
    /// "movie" or "tv".
    pub media_type: String,
    pub title: String,
    pub year: Option<u32>,
    /// Rotten Tomatoes' critics score.
    pub rt: u8,
    pub rt_url: String,
    /// Films: the day it reached streaming. Series: its first episode. `YYYY-MM-DD`.
    pub date: String,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub original_language: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    /// Director or creators, then the leads.
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub backdrop_url: Option<String>,
    /// 0..1, how likely he would pick it, by the decision model. `None` when it was not
    /// asked or did not answer.
    #[serde(default)]
    pub fit: Option<f64>,
}

impl FreshItem {
    pub fn key(&self) -> String {
        format!("{}:{}", self.media_type, self.tmdb_id)
    }
}

/// Headings of `taste_profile.md` that say what he is drawn to. Kept short on purpose: a
/// decision model reads worse the more it is given that does not bear on the question.
/// Co-viewer sections never leave the machine.
const TASTE_HEADINGS: &[&str] = &["HOW he chooses", "Genres", "Signal"];

pub fn taste_text(profile: &str, loved: &[String]) -> Option<String> {
    let mut out: Vec<String> = profile
        .split("\n## ")
        .skip(1)
        .filter(|chunk| TASTE_HEADINGS.iter().any(|h| chunk.starts_with(h)))
        .map(|chunk| format!("## {}", chunk.trim()))
        .collect();
    if out.is_empty() {
        return None;
    }
    if !loved.is_empty() {
        out.push(format!(
            "Titles he has rated as loved: {}",
            loved.join(", ")
        ));
    }
    Some(out.join("\n\n"))
}

pub const SNAP_URL: &str = "https://api.subq.ai/v1/systemone";
pub const SNAP_MODEL: &str = "subq-snap-1.2";

/// The decision-model request for one title: two yes/no questions about one small item.
pub fn fit_request(taste: &str, item: &FreshItem) -> Value {
    json!({
        "model": SNAP_MODEL,
        "state": {
            "viewer": taste,
            "title": {
                "name": item.title,
                "kind": if item.media_type == "tv" { "series" } else { "film" },
                "genres": item.genres,
                "original_language": item.original_language,
                "made_by_and_starring": item.people,
                "description": item.overview,
            }
        },
        "questions": {
            "lane": {
                "type": "noul",
                "instructions": "Does `title` belong to one of the genres or modes that `viewer` gravitates to?",
                "criteria": {
                    "true": "its genre, subject or tone is one the viewer text names as drawing them",
                    "false": "it is a kind of programme the viewer text never points toward"
                }
            },
            "want": {
                "type": "noul",
                "instructions": "Is `viewer` likely to choose to watch `title`?",
                "criteria": {
                    "true": "the viewer's stated rules and tastes make this a probable pick",
                    "false": "the viewer's stated rules and tastes make this an unlikely pick"
                }
            }
        }
    })
}

/// The mean of the two probabilities, or `None` when either is missing.
pub fn fit_from_reply(reply: &Value) -> Option<f64> {
    let p = |name: &str| reply["answers"][name]["noul"].as_f64();
    Some((p("lane")? + p("want")?) / 2.0)
}

/// How much being newer is worth beside the fit (0..1): enough that this week's release is
/// not stuck behind a two-month-old one of about the same fit.
const NEWNESS_WEIGHT: f64 = 0.15;

fn newness(item: &FreshItem, today: NaiveDate) -> f64 {
    let window = if item.media_type == "tv" {
        SERIES_WINDOW_DAYS
    } else {
        FILM_WINDOW_DAYS
    };
    NaiveDate::parse_from_str(&item.date, "%Y-%m-%d")
        .map(|d| 1.0 - ((today - d).num_days() as f64 / window as f64).clamp(0.0, 1.0))
        .unwrap_or(0.0)
}

/// Best first. With fit scores: fit plus a little for newness (an unanswered one counts as
/// middling). With none at all: stories before documentaries, then the critics' score,
/// then the newer.
pub fn sort_items(items: &mut [FreshItem], today: NaiveDate) {
    if items.iter().any(|i| i.fit.is_some()) {
        let value = |i: &FreshItem| i.fit.unwrap_or(0.5) + NEWNESS_WEIGHT * newness(i, today);
        items.sort_by(|a, b| value(b).total_cmp(&value(a)));
    } else {
        let doc = |i: &FreshItem| i.genres.iter().any(|g| g == "Documentary");
        items.sort_by(|a, b| {
            doc(a)
                .cmp(&doc(b))
                .then(b.rt.cmp(&a.rt))
                .then(b.date.cmp(&a.date))
        });
    }
}

/// Keep the best `KEEP_PER_KIND` of each kind, order preserved.
pub fn trim_per_kind(items: Vec<FreshItem>) -> Vec<FreshItem> {
    let mut kept = std::collections::HashMap::<String, usize>::new();
    items
        .into_iter()
        .filter(|i| {
            let n = kept.entry(i.media_type.clone()).or_default();
            *n += 1;
            *n <= KEEP_PER_KIND
        })
        .collect()
}

/// What the last refresh found (`fresh_picks.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FreshStore {
    /// Unix seconds of the last refresh that produced `items`.
    #[serde(default)]
    pub fetched_at: u64,
    #[serde(default)]
    pub items: Vec<FreshItem>,
    /// Why the latest attempt failed, cleared by the next success.
    #[serde(default)]
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Entries from real MDBList batch replies, recorded 2026-12-07.
    const FILMS: &str = include_str!("../tests/fixtures/fresh/mdblist_batch_films.json");
    const SERIES: &str = include_str!("../tests/fixtures/fresh/mdblist_batch_series.json");
    // A real reply from the decision model to `fit_request`, recorded the same day.
    const FIT_REPLY: &str = include_str!("../tests/fixtures/fresh/snap_fit_reply.json");

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn item(title: &str, kind: &str, rt: u8, date: &str, genre: &str) -> FreshItem {
        FreshItem {
            title: title.into(),
            media_type: kind.into(),
            rt,
            date: date.into(),
            genres: vec![genre.into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_score_needs_enough_reviews_behind_it() {
        let films: Vec<Value> = serde_json::from_str(FILMS).unwrap();
        let got = well_scored(&films, false);
        assert_eq!(got.len(), 2, "both films clear 90% with many reviews");
        assert_eq!((got[0].tmdb_id, got[0].rt), (1401459, 91));
        assert_eq!(got[0].rt_url, "https://www.rottentomatoes.com/m/fjord");
        // Cupertino has 37 reviews; Adventure Time: Side Quests only 7, at 100%.
        let series: Vec<Value> = serde_json::from_str(SERIES).unwrap();
        let scores: Vec<u8> = well_scored(&series, true).iter().map(|s| s.rt).collect();
        assert_eq!(scores, [100]);
        assert!(well_scored(&[json!({"title": "no ratings"})], false).is_empty());
    }

    #[test]
    fn discover_asks_for_the_window_of_each_kind() {
        let q = discover_filters(false, day("2026-12-07"));
        assert!(q.contains(&("primary_release_date.gte", "2025-12-07".to_string())));
        let q = discover_filters(true, day("2026-12-07"));
        assert!(q.contains(&("first_air_date.gte", "2026-06-10".to_string())));
    }

    #[test]
    fn unwanted_kinds() {
        let g = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_unwanted_kind(&g(&["Reality"])));
        assert!(is_unwanted_kind(&g(&["Documentary", "Music"])));
        assert!(!is_unwanted_kind(&g(&["Documentary"])));
        assert!(!is_unwanted_kind(&g(&["Drama", "Music"])));
    }

    #[test]
    fn the_taste_text_holds_his_sections_only() {
        let profile = "# t\n\n## HOW he chooses (rules)\n1. tone\n\n## Co-viewers — A + B\nB likes musicals\n\n## Genres & modes\n- noir\n";
        let t = taste_text(profile, &["Dark".to_string()]).unwrap();
        assert!(t.contains("1. tone") && t.contains("noir") && t.contains("Dark"));
        assert!(!t.contains("musicals"));
        assert_eq!(taste_text("no sections here", &[]), None);
    }

    #[test]
    fn a_recorded_reply_gives_a_fit_between_0_and_1() {
        let reply: Value = serde_json::from_str(FIT_REPLY).unwrap();
        let fit = fit_from_reply(&reply).unwrap();
        assert!((0.0..=1.0).contains(&fit), "{fit}");
        assert_eq!(fit_from_reply(&json!({"answers": {}})), None);
    }

    #[test]
    fn fit_orders_first_and_newness_breaks_near_ties() {
        let mut items = vec![
            item("old good", "movie", 99, "2026-09-10", "Drama"),
            item("new good", "movie", 91, "2026-12-01", "Drama"),
            item("poor fit", "movie", 100, "2026-12-01", "Drama"),
        ];
        items[0].fit = Some(0.80);
        items[1].fit = Some(0.78);
        items[2].fit = Some(0.20);
        sort_items(&mut items, day("2026-12-07"));
        let order: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(order, ["new good", "old good", "poor fit"]);
    }

    #[test]
    fn without_fit_scores_stories_come_before_documentaries() {
        let mut items = vec![
            item("doc", "movie", 100, "2026-12-01", "Documentary"),
            item("older drama", "movie", 93, "2026-10-01", "Drama"),
            item("top drama", "movie", 97, "2026-11-01", "Drama"),
        ];
        sort_items(&mut items, day("2026-12-07"));
        let order: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(order, ["top drama", "older drama", "doc"]);
    }
}
