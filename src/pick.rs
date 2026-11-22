//! "New pick": one film or series at a time, chosen from his taste profile and a few
//! live web searches (2026-11-22, Fredrik: "one new pick at a time ... structured online
//! searching ... as informed as possible based on everything it knows about my taste").
//!
//! The split follows the arsenal-and-harness rule. Everything exact is code here: what
//! counts as his taste (the solo sections of `taste_profile.md`, the ledger's ratings),
//! what must never be offered (seen, listed, recommended, offered before), how the
//! answer is parsed and verified. Only the judgement, which title and why, goes to the
//! model, and it is Claude Haiku 5.5 on the plan's API credit (key `SPELA_ANTHROPIC_API_KEY`,
//! one key per project) with Anthropic's web search tool. This module is the pure part:
//! building the request, reading the reply, pricing the call. The HTTP call and the
//! checks against TMDB live in `server.rs`.

use serde_json::{json, Value};

pub const MODEL: &str = "claude-haiku-5-5";
/// Most searches one pick may run. Each costs about a cent, so this is the price cap.
pub const MAX_SEARCHES: u32 = 4;

/// Haiku 5.5 list price per million tokens, for prompts up to 100K tokens.
const IN_PER_M: f64 = 0.10;
const OUT_PER_M: f64 = 0.50;
const CACHE_READ_PER_M: f64 = 0.01;
const CACHE_WRITE_PER_M: f64 = 0.125;
/// Anthropic's web search tool: $10 per 1,000 searches.
const PER_SEARCH: f64 = 0.01;

/// Headings of `taste_profile.md` that describe HIM, alone. The co-viewer sections hold
/// other people's tastes and stay out of a request to an outside service, and the
/// storage notes say nothing about what he likes.
const SOLO_HEADINGS: &[&str] = &[
    "HOW he chooses",
    "Streaming",
    "Genres",
    "Anchor data points",
    "Currently watching",
    "Watched & LOVED",
    "Recommender engine notes",
    "Signal",
];

/// The solo part of the taste profile: the preamble and every section whose heading
/// starts with one of `SOLO_HEADINGS`, minus anything else.
pub fn solo_profile(full: &str) -> String {
    let mut out = String::new();
    let mut keep = true; // the preamble before the first section
    for (i, chunk) in full.split("\n## ").enumerate() {
        if i > 0 {
            let heading = chunk.lines().next().unwrap_or("");
            keep = SOLO_HEADINGS.iter().any(|h| heading.starts_with(h));
            if keep {
                out.push_str("\n## ");
            }
        }
        if keep {
            out.push_str(chunk);
        }
    }
    out.trim().to_string()
}

/// What changes from one pick to the next.
#[derive(Debug, Default, Clone)]
pub struct PickContext {
    pub today: String,
    pub loved: Vec<String>,
    pub not_for_me: Vec<String>,
    pub recent: Vec<String>,
    /// Everything that must not be offered: seen, listed, recommended, offered before,
    /// and titles an earlier attempt of this same click had to drop.
    pub exclude: Vec<String>,
}

const INSTRUCTIONS: &str = "You choose ONE film or series for Fredrik to watch next. \
Below is his own taste profile, which he keeps for exactly this. Treat its first section, \
how he chooses, as the rules, and the data points as evidence.

Method: read his taste, search the web for what is new and well reviewed right now and \
for lists in his lanes, check the candidate's critic score, and decide. Prefer a title \
released or premiering in the last twelve months that clears his critics bar; if nothing \
recent fits him, an older acclaimed title he has not seen is fine. Vary the lane from \
what he was offered before. Never offer anything on his exclusion list, even under \
another title, and treat every title his profile names as watched, loved or disliked as \
seen: the exclusion list is the ledger, and the profile holds more than the ledger does. Do not pick a sequel to something he has not seen.

Answer with exactly one JSON object and nothing after it:
{\"title\": \"<exact title as released>\", \"media_type\": \"movie\" or \"tv\", \
\"year\": <release or premiere year>, \
\"why\": \"<two sentences at most: the tone of it, and which of his tastes it meets, naming one of his own favourites it resembles. Plain words, no plot summary.>\"}";

/// Build the `(system, user)` texts. The system text is the stable half (instructions and
/// his taste profile) so the provider can cache it; the user text changes every time.
pub fn build_prompt(profile: &str, ctx: &PickContext) -> (String, String) {
    let system = format!("{INSTRUCTIONS}\n\n=== HIS TASTE PROFILE ===\n{profile}");
    let list = |label: &str, items: &[String]| -> String {
        if items.is_empty() {
            format!("{label}: (none)\n")
        } else {
            format!("{label}: {}\n", items.join("; "))
        }
    };
    let user = format!(
        "Today is {}.\n{}{}{}{}\nPick one now.",
        ctx.today,
        list("He loved (rated in the ledger)", &ctx.loved),
        list("He did not like (rated no)", &ctx.not_for_me),
        list("Watched most recently", &ctx.recent),
        list("EXCLUDE, never offer these", &ctx.exclude),
    );
    (system, user)
}

/// The model's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct PickDraft {
    pub title: String,
    pub is_tv: bool,
    pub year: Option<u32>,
    pub why: String,
}

/// Read the pick out of the reply text. The reply may carry prose before the object and a
/// code fence around it; the LAST object that has a `title` is the answer.
pub fn extract_pick(text: &str) -> Option<PickDraft> {
    let bytes: Vec<char> = text.chars().collect();
    let mut found: Option<Value> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '{' {
            // find the matching close, string- and escape-aware
            let (mut depth, mut in_str, mut esc, mut j) = (0i32, false, false, i);
            while j < bytes.len() {
                let c = bytes[j];
                if in_str {
                    if esc {
                        esc = false;
                    } else if c == '\\' {
                        esc = true;
                    } else if c == '"' {
                        in_str = false;
                    }
                } else if c == '"' {
                    in_str = true;
                } else if c == '{' {
                    depth += 1;
                } else if c == '}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            if depth == 0 && j < bytes.len() {
                let s: String = bytes[i..=j].iter().collect();
                if let Ok(v) = serde_json::from_str::<Value>(&s) {
                    if v.get("title").and_then(|t| t.as_str()).is_some() {
                        found = Some(v);
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    let v = found?;
    let title = v["title"].as_str()?.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let media = v["media_type"].as_str().unwrap_or("movie");
    Some(PickDraft {
        title,
        is_tv: matches!(media, "tv" | "series" | "show"),
        year: v["year"]
            .as_u64()
            .or_else(|| v["year"].as_str().and_then(|s| s.get(..4)?.parse().ok()))
            .map(|y| y as u32),
        why: v["why"].as_str().unwrap_or("").trim().to_string(),
    })
}

/// The reply's text: every `text` block after the last search result, joined. Blocks before
/// it are the model thinking aloud between searches and are not the answer.
pub fn reply_text(content: &[Value]) -> String {
    let start = content
        .iter()
        .rposition(|b| b["type"] == "web_search_tool_result")
        .map(|i| i + 1)
        .unwrap_or(0);
    content[start..]
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

/// Dollars for one reply, from its `usage` object at list price. A logged cost is a
/// claim about a price: the first paid week is checked against the Console's own report.
pub fn cost_usd(usage: &Value) -> f64 {
    let n = |k: &str| usage[k].as_f64().unwrap_or(0.0);
    let searches = usage["server_tool_use"]["web_search_requests"]
        .as_f64()
        .unwrap_or(0.0);
    (n("input_tokens") * IN_PER_M
        + n("output_tokens") * OUT_PER_M
        + n("cache_read_input_tokens") * CACHE_READ_PER_M
        + n("cache_creation_input_tokens") * CACHE_WRITE_PER_M)
        / 1_000_000.0
        + searches * PER_SEARCH
}

/// The request body for one call. `messages` already holds the conversation so far (a
/// `pause_turn` reply is sent back as it came).
pub fn request_body(system: &str, messages: &[Value]) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 4096,
        "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
        "tools": [{
            "type": "web_search_20250305",
            "name": "web_search",
            "max_uses": MAX_SEARCHES,
            "user_location": {"type": "approximate", "country": "SE"}
        }],
        "messages": messages,
    })
}

/// A title reduced to what identifies it: lower case, letters and digits only, a trailing
/// year in brackets dropped, so "Dept. Q", "dept q" and "Dept. Q (2025)" are one.
pub fn norm_title(t: &str) -> String {
    let t = t.trim();
    let t = match t.rfind('(') {
        Some(i)
            if t.ends_with(')') && t[i + 1..t.len() - 1].chars().all(|c| c.is_ascii_digit()) =>
        {
            &t[..i]
        }
        _ => t,
    };
    t.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Is the pick on the exclusion list, under the title the model gave or the one TMDB
/// resolved it to?
pub fn is_excluded(names: &[&str], exclude: &std::collections::HashSet<String>) -> bool {
    names.iter().any(|n| {
        let k = norm_title(n);
        !k.is_empty() && exclude.contains(&k)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = "# Fredrik — taste\n\npreamble line\n\n## HOW he chooses (rules)\n1. RT 88\n\n## Co-viewers — Fredrik + Patrik (movie-night mode)\nPatrik loves Poor Things\n\n## Where seen-status actually lives\nstorage notes\n\n## Signal 2026-10-06 — the Babylon Berlin lane (solo-Fredrik)\nlikes Babylon Berlin\n\n## Co-viewers — Fredrik + David\nDavid likes The Substance\n";

    #[test]
    fn the_solo_profile_keeps_his_sections_and_drops_other_people_and_storage_notes() {
        let s = solo_profile(PROFILE);
        assert!(s.contains("preamble line"));
        assert!(s.contains("HOW he chooses"));
        assert!(s.contains("Babylon Berlin lane"));
        assert!(
            !s.contains("Patrik"),
            "co-viewer sections never leave the machine"
        );
        assert!(!s.contains("David"));
        assert!(!s.contains("storage notes"));
    }

    #[test]
    fn the_prompt_keeps_the_stable_text_in_the_system_half() {
        let ctx = PickContext {
            today: "2026-11-22".into(),
            loved: vec!["Silo".into()],
            exclude: vec!["Heathers".into(), "Booksmart".into()],
            ..Default::default()
        };
        let (system, user) = build_prompt("PROFILE TEXT", &ctx);
        assert!(system.contains("PROFILE TEXT"));
        assert!(!user.contains("PROFILE TEXT"));
        assert!(user.contains("2026-11-22") && user.contains("Silo"));
        assert!(user.contains("Heathers; Booksmart"));
        // Two prompts with different exclusions share the identical system half.
        let (system2, _) = build_prompt("PROFILE TEXT", &PickContext::default());
        assert_eq!(system, system2, "the cached half must not change per call");
    }

    #[test]
    fn the_pick_is_the_last_json_object_with_a_title_even_inside_a_fence() {
        let text = "I searched.\nCandidate {\"note\": 1} first.\n```json\n{\"title\": \"Dept. Q\", \"media_type\": \"tv\", \"year\": 2025, \"why\": \"Dry {nordic} noir, like Babylon Berlin.\"}\n```";
        let p = extract_pick(text).unwrap();
        assert_eq!(p.title, "Dept. Q");
        assert!(p.is_tv);
        assert_eq!(p.year, Some(2025));
        assert!(
            p.why.contains("{nordic}"),
            "braces inside a string do not end the object"
        );
    }

    #[test]
    fn a_year_given_as_text_and_a_missing_type_are_read() {
        let p =
            extract_pick("{\"title\": \"Pillion\", \"year\": \"2025\", \"why\": \"x\"}").unwrap();
        assert_eq!(p.year, Some(2025));
        assert!(!p.is_tv, "no media_type means a film");
    }

    #[test]
    fn titles_compare_without_case_punctuation_or_a_trailing_year() {
        assert_eq!(norm_title("Dept. Q"), norm_title("dept q (2025)"));
        assert_ne!(norm_title("The Curse"), norm_title("The Curse 2"));
        let ex: std::collections::HashSet<String> = ["Heathers", "Dept. Q"]
            .iter()
            .map(|t| norm_title(t))
            .collect();
        assert!(is_excluded(&["HEATHERS"], &ex));
        assert!(
            is_excluded(&["Something Else", "Dept Q (2025)"], &ex),
            "either name may match"
        );
        assert!(!is_excluded(&["Pillion"], &ex));
        assert!(!is_excluded(&[""], &ex), "an empty title never matches");
    }

    #[test]
    fn a_reply_without_a_pick_is_none() {
        assert!(extract_pick("I could not decide.").is_none());
        assert!(extract_pick("{\"title\": \"\"}").is_none());
    }

    #[test]
    fn the_answer_is_the_text_after_the_last_search_result() {
        let content = vec![
            json!({"type": "text", "text": "Let me search. "}),
            json!({"type": "server_tool_use", "name": "web_search"}),
            json!({"type": "web_search_tool_result", "content": []}),
            json!({"type": "text", "text": "{\"title\": \"A\"}"}),
        ];
        assert_eq!(reply_text(&content), "{\"title\": \"A\"}");
    }

    #[test]
    fn the_cost_counts_tokens_and_searches_at_list_price() {
        let usage = json!({
            "input_tokens": 10000, "output_tokens": 1000,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
            "server_tool_use": {"web_search_requests": 3}
        });
        // 10k in = $0.001, 1k out = $0.0005, 3 searches = $0.03
        assert!((cost_usd(&usage) - 0.0315).abs() < 1e-9);
    }

    #[test]
    fn the_request_names_haiku_and_caps_the_searches() {
        let body = request_body("SYS", &[json!({"role": "user", "content": "go"})]);
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["tools"][0]["max_uses"], MAX_SEARCHES);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body.get("temperature").is_none(),
            "Haiku 5.5 rejects sampling settings"
        );
    }
}
