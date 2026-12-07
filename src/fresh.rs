//! "Fresh on Rotten Tomatoes": the newest films and series critics rate 90% or higher,
//! read from RT's browse pages by code and sorted to the owner's taste (2026-12-07,
//! "I'd just like to not have to surf around on RT for anything new and promising").
//!
//! This is the pure half: reading the pages, the filters, the taste question and the
//! ordering. The fetching, the TMDB lookups and the endpoints live in `server.rs`.
//!
//! Rotten Tomatoes' terms forbid automated collection (see
//! `docs/rt_score_fetch_research_2026-07-13.md`); the owner asked for it anyway, for a
//! private remote. So the browse pages (which robots.txt allows) are read three requests
//! a day, under an honest user agent.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The critics' score a title needs to be listed at all.
pub const MIN_SCORE: u8 = 90;
/// A film counts as new this long after it reached streaming.
pub const FILM_WINDOW_DAYS: i64 = 90;
/// A series counts as new this long after its FIRST episode. Returning seasons of older
/// shows are left out: starting at season three is not a discovery.
pub const SERIES_WINDOW_DAYS: i64 = 180;
/// Most of each kind kept, so that dismissing one reveals the next.
pub const KEEP_PER_KIND: usize = 16;
pub const USER_AGENT: &str = "spela/3 (private media remote)";

/// `(url, is_tv)`. `?page=N` renders the first N pages in one reply. Films are the
/// certified-fresh releases at home, newest first. RT offers no certified list for series,
/// so those come from the fresh lists, by latest episode and by popularity.
pub const LISTS: [(&str, bool); 3] = [
    (
        "https://www.rottentomatoes.com/browse/movies_at_home/critics:certified_fresh~sort:newest?page=3",
        false,
    ),
    (
        "https://www.rottentomatoes.com/browse/tv_series_browse/critics:fresh~sort:newest?page=4",
        true,
    ),
    (
        "https://www.rottentomatoes.com/browse/tv_series_browse/critics:fresh~sort:popular?page=3",
        true,
    ),
];

/// One tile of a browse page.
#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub path: String,
    pub title: String,
    pub score: u8,
    /// "Streaming Dec 4, 2026" on films, "Latest Episode: Dec 07" on series, or nothing.
    pub date_line: Option<String>,
}

fn after<'a>(s: &'a str, marker: &str) -> Option<&'a str> {
    s.find(marker).map(|i| &s[i + marker.len()..])
}

/// The text of the element whose opening tag holds `marker`.
fn element_text(segment: &str, marker: &str) -> Option<String> {
    let rest = after(segment, marker)?;
    let body = after(rest, ">")?;
    let end = body.find('<')?;
    let text = unescape(body[..end].trim());
    (!text.is_empty()).then_some(text)
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|e| *e <= 8) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let ch = match name {
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            _ => name
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Every scored tile on a browse page. A page that yields none has changed its layout
/// (or is not a browse page), which the caller reports rather than shows as "nothing new".
pub fn parse_browse(html: &str) -> Vec<Tile> {
    html.split("data-media-url=\"")
        .skip(1)
        .filter_map(|segment| {
            let path = segment[..segment.find('"')?].to_string();
            let title = element_text(segment, "data-qa=\"discovery-media-list-item-title\"")?;
            let score = element_text(segment, "slot=\"criticsScore\"")?
                .trim_end_matches('%')
                .parse()
                .ok()?;
            Some(Tile {
                path,
                title,
                score,
                date_line: element_text(
                    segment,
                    "data-qa=\"discovery-media-list-item-start-date\"",
                ),
            })
        })
        .collect()
}

fn streaming_date(line: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(line.strip_prefix("Streaming ")?.trim(), "%b %d, %Y").ok()
}

/// RT disambiguates a reused title with a year at the end of the path (`/m/atonement_2026`).
fn path_year(path: &str) -> Option<u32> {
    let last = path.rsplit('_').next()?;
    (last.len() == 4)
        .then(|| last.parse().ok())
        .flatten()
        .filter(|y| (1900..2100).contains(y))
}

/// A tile worth looking up.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub title: String,
    pub is_tv: bool,
    pub score: u8,
    pub path: String,
    /// Films only: the day it reached streaming.
    pub streaming: Option<NaiveDate>,
    pub year_hint: Option<u32>,
}

/// The tiles that clear the score bar and, for films, are already out and recent. A series'
/// age is not on the page, so it is checked after the lookup.
pub fn candidates(pages: &[(Vec<Tile>, bool)], today: NaiveDate) -> Vec<Candidate> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (tiles, is_tv) in pages {
        for t in tiles {
            if t.score < MIN_SCORE || !seen.insert(t.path.clone()) {
                continue;
            }
            let streaming = t.date_line.as_deref().and_then(streaming_date);
            if !is_tv {
                match streaming {
                    Some(d) if within(d, today, FILM_WINDOW_DAYS) => {}
                    _ => continue,
                }
            }
            out.push(Candidate {
                title: t.title.clone(),
                is_tv: *is_tv,
                score: t.score,
                path: t.path.clone(),
                streaming: if *is_tv { None } else { streaming },
                year_hint: path_year(&t.path).or_else(|| {
                    streaming
                        .filter(|_| !is_tv)
                        .map(|d| chrono::Datelike::year(&d) as u32)
                }),
            });
        }
    }
    out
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
    /// The critics' score on RT's list.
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

    // Tiles copied verbatim from the two browse pages, fetched 2026-12-07.
    const FILMS: &str = include_str!("../tests/fixtures/rt/browse_films.html");
    const SERIES: &str = include_str!("../tests/fixtures/rt/browse_series.html");
    // A real reply from the decision model to `fit_request`, recorded 2026-12-07.
    const FIT_REPLY: &str = include_str!("../tests/fixtures/rt/snap_fit_reply.json");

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
    fn a_real_browse_page_gives_titles_scores_and_dates() {
        let films = parse_browse(FILMS);
        let titles: Vec<&str> = films.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Clayface", "Wildwood", "Case 137", "California Schemin'"]
        );
        assert_eq!(films[1].score, 97);
        assert_eq!(films[1].path, "/m/wildwood");
        assert_eq!(films[2].date_line.as_deref(), Some("Streaming Dec 4, 2026"));
        let series = parse_browse(SERIES);
        assert!(!series.is_empty());
        assert!(series[0]
            .date_line
            .as_deref()
            .unwrap()
            .starts_with("Latest Episode:"));
        assert!(parse_browse("<html><body>Access denied</body></html>").is_empty());
    }

    #[test]
    fn candidates_are_out_recent_and_scored_90_or_more() {
        let pages = vec![(parse_browse(FILMS), false), (parse_browse(FILMS), false)];
        let got = candidates(&pages, day("2026-12-07"));
        let titles: Vec<&str> = got.iter().map(|c| c.title.as_str()).collect();
        // Clayface is 77% and not out until the 8th; Wildwood is out on the 8th too.
        // The second copy of the page adds nothing.
        assert_eq!(titles, ["Case 137", "California Schemin'"]);
        assert_eq!(got[0].year_hint, Some(2025), "the year in the path wins");
        assert_eq!(got[1].year_hint, Some(2026), "else the streaming year");
        assert!(
            candidates(&pages, day("2027-06-01")).is_empty(),
            "old releases drop out"
        );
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
