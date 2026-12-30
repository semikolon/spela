//! The viewer's side of a play, step for step: the page that waits for a source
//! (`openInVlc` in static/remote.html), the launcher that starts VLC, VLC's own requests as seen
//! in the server's log, and the bridge that reports what VLC does.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio_stream::StreamExt;

use crate::world::{Listed, World};

/// What VLC shows within this long is a prompt start.
pub const PROMPT: Duration = Duration::from_secs(8);

pub struct Page {
    http: reqwest::Client,
    base: String,
    pub list: Vec<Value>,
    /// Every answer of the readiness poll took at most this long.
    pub slowest_poll: Duration,
}

/// What the page hands to the system: the address the launcher opens VLC with.
#[derive(Clone, Debug)]
pub struct Handed {
    pub playlist: String,
    /// The result the walk ended on, which need not be the one that was clicked.
    pub id: u64,
}

impl Page {
    pub fn at(world: &World) -> Page {
        Page {
            http: reqwest::Client::new(),
            base: world.base.clone(),
            list: vec![],
            slowest_poll: Duration::ZERO,
        }
    }

    pub async fn get(&self, path: &str) -> Value {
        let r = self
            .http
            .get(format!("{}{path}", self.base))
            .timeout(Duration::from_secs(60))
            .send()
            .await;
        let text = r
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .text()
            .await
            .unwrap();
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("{path}: {text}"))
    }

    pub async fn post(&self, path: &str, body: Value) -> Value {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .json(&body)
            .timeout(Duration::from_secs(60))
            .send();
        r.await
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .json()
            .await
            .unwrap_or(Value::Null)
    }

    /// Types a title into the search field, with VLC chosen as the player.
    pub async fn search(&mut self, what: &str) -> &[Value] {
        let q: String = what.replace(' ', "%20");
        let d = self.get(&format!("/search?q={q}&target=vlc")).await;
        self.list = d["results"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("no results: {d}"));
        &self.list
    }

    pub fn row(&self, l: &Listed) -> u64 {
        let same = |r: &&Value| {
            r["info_hash"] == json!(l.hash)
                && r["file_index"].as_u64().unwrap_or(0) == l.index as u64
        };
        self.list
            .iter()
            .find(same)
            .unwrap_or_else(|| panic!("{l:?} is not in {:#?}", self.list))["id"]
            .as_u64()
            .unwrap()
    }

    fn pin(&self, id: u64) -> String {
        let r = self
            .list
            .iter()
            .find(|r| r["id"] == json!(id))
            .expect("the row that was clicked");
        let mut q = format!("ih={}", r["info_hash"].as_str().unwrap());
        if let Some(fi) = r["file_index"].as_u64() {
            q += &format!("&fi={fi}");
        }
        q
    }

    /// One readiness poll, as the page sends it.
    pub async fn poll(&mut self, id: u64) -> Value {
        let began = Instant::now();
        let d = self.get(&format!("/vlc/{id}/ready?{}", self.pin(id))).await;
        self.slowest_poll = self.slowest_poll.max(began.elapsed());
        d
    }

    /// Clicks a row: waits as the page waits, walks past dead sources as it walks, and hands
    /// over the playlist. An error is what the viewer would read.
    pub async fn play(&mut self, mut id: u64, patience: Duration) -> Result<Handed, String> {
        let began = Instant::now();
        loop {
            if began.elapsed() > patience {
                return Err(format!("still waiting after {patience:?}"));
            }
            let d = self.poll(id).await;
            if let Some(e) = d["error"].as_str() {
                return Err(e.into());
            }
            if d["ready"] == json!(true) {
                break;
            }
            if let Some(to) = d["switch_to"].as_u64() {
                id = to;
                continue;
            }
            if d["dead"] == json!(true) || d["dv_profile5"] == json!(true) {
                let marked = |r: &Value| {
                    ["cam", "dub"].iter().any(|m| r[m] == json!(true)) || !r["other_year"].is_null()
                };
                let next = self
                    .list
                    .iter()
                    .find(|r| r["id"].as_u64() > Some(id) && !marked(r));
                id = next.ok_or("None of the tried sources could build a playable buffer.")?["id"]
                    .as_u64()
                    .unwrap();
                continue;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let r = self
            .http
            .get(format!("{}/vlc/{id}/open.m3u?{}", self.base, self.pin(id)))
            .send()
            .await;
        let r = r.map_err(|_| "spela unreachable")?;
        if !r.status().is_success() {
            return Err("Couldn't resolve that source.".into());
        }
        let m3u = r.text().await.unwrap();
        let url = m3u
            .lines()
            .find(|l| l.starts_with("http"))
            .ok_or("No stream URL.")?
            .to_string();
        let probe = self
            .http
            .get(&url)
            .header("Range", "bytes=0-1")
            .timeout(Duration::from_secs(6))
            .send()
            .await;
        if let Ok(p) = probe {
            if !p.status().is_success() {
                return Err(format!(
                    "That source can't be served right now (HTTP {}).",
                    p.status()
                ));
            }
        }
        Ok(Handed {
            playlist: url.replacen("/stream?", "/open.m3u?", 1),
            id,
        })
    }
}

/// VLC with one film open.
pub struct Vlc {
    http: reqwest::Client,
    pub stream: String,
    /// The options in the playlist, `start-time` and the like.
    pub options: Vec<String>,
    /// The subtitle file it was given beside the film.
    pub extra_subtitle: Option<String>,
    /// From the start of the program to the first picture on the screen.
    pub first_picture: Duration,
}

impl Vlc {
    /// Starts VLC the way the launcher does and waits for the picture.
    pub async fn open(h: &Handed) -> Vlc {
        let http = reqwest::Client::builder()
            .user_agent("VLC/3.0.24 LibVLC/3.0.24")
            .build()
            .unwrap();
        let began = Instant::now();
        let playlist = http
            .get(&h.playlist)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let options = playlist
            .lines()
            .filter_map(|l| l.strip_prefix("#EXTVLCOPT:"))
            .map(String::from)
            .collect();
        let stream = playlist
            .lines()
            .find(|l| l.starts_with("http"))
            .expect("a stream in the playlist")
            .to_string();
        // `--input-slave`: VLC opens nothing before this is answered.
        let sub = http
            .get(h.playlist.replacen("open.m3u", "sub.srt", 1))
            .timeout(Duration::from_secs(120));
        let sub = sub.send().await.expect("an answer about the subtitle");
        let extra_subtitle = if sub.status().is_success() {
            sub.text().await.ok()
        } else {
            None
        };
        // The start, then the end, where the index is.
        let head = http
            .get(&stream)
            .header("Range", "bytes=0-")
            .send()
            .await
            .unwrap();
        assert!(
            head.status().is_success(),
            "the stream answers {}",
            head.status()
        );
        let len = head.content_length().unwrap();
        let tail = http
            .get(&stream)
            .header("Range", format!("bytes={}-", len - 100_000))
            .send()
            .await
            .unwrap();
        assert_eq!(tail.bytes().await.unwrap().len(), 100_000);
        picture(&stream, 0).await;
        Vlc {
            http,
            stream,
            options,
            extra_subtitle,
            first_picture: began.elapsed(),
        }
    }

    /// Watches from a byte on, at the film's own speed times `speed`, asking again from where it
    /// was when the connection breaks (`--http-reconnect`). Returns the bytes and the longest wait.
    pub async fn watch(&self, from: u64, bytes: u64, speed: f64) -> (Vec<u8>, Duration) {
        let (mut got, mut longest): (Vec<u8>, _) =
            (Vec::with_capacity(bytes as usize), Duration::ZERO);
        let (began, mut last) = (Instant::now(), Instant::now());
        while (got.len() as u64) < bytes {
            assert!(
                last.elapsed() < Duration::from_secs(60),
                "nothing for a minute at byte {}",
                got.len()
            );
            let at = from + got.len() as u64;
            let r = self
                .http
                .get(&self.stream)
                .header("Range", format!("bytes={at}-"))
                .send()
                .await;
            let Ok(r) = r else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            assert!(
                r.status().is_success(),
                "VLC would stop here: {} at byte {at}",
                r.status()
            );
            let mut body = r.bytes_stream();
            loop {
                let next = tokio::time::timeout(Duration::from_secs(40), body.next()).await;
                let next =
                    next.unwrap_or_else(|_| panic!("the film stands still at byte {}", got.len()));
                let Some(Ok(piece)) = next else { break };
                got.extend(&piece);
                longest = longest.max(last.elapsed());
                last = Instant::now();
                if got.len() as u64 >= bytes {
                    break;
                }
                // 3 MB/s is what the films here need.
                let due = Duration::from_secs_f64(got.len() as f64 / (3e6 * speed));
                if let Some(ahead) = due.checked_sub(began.elapsed()) {
                    tokio::time::sleep(ahead).await;
                    last = Instant::now();
                }
            }
        }
        got.truncate(bytes as usize);
        (got, longest)
    }

    /// What the bridge tells spela every few seconds of a play.
    pub async fn reports(page: &Page, title: &str, imdb: &str, at: f64, of: f64) -> Value {
        page.post(
            "/position",
            json!({"imdb_id": imdb, "title": title, "seconds": at, "duration": of}),
        )
        .await
    }

    /// He quits VLC; the bridge sees it gone.
    pub async fn quits(page: &Page, title: &str) -> Value {
        page.post("/vlc/gone", json!({"title": title})).await
    }
}

/// Decodes a few pictures from the address, from so many seconds in. Fails when nothing can be shown.
pub async fn picture(url: &str, at: u32) {
    let mut c = tokio::process::Command::new("ffmpeg");
    c.args([
        "-v",
        "error",
        "-ss",
        &at.to_string(),
        "-i",
        url,
        "-map",
        "0:v:0",
        "-frames:v",
        "5",
        "-f",
        "null",
        "-",
    ]);
    let out = tokio::time::timeout(Duration::from_secs(90), c.kill_on_drop(true).output()).await;
    let out = out.expect("no picture within 90 s").unwrap();
    assert!(
        out.status.success(),
        "no picture: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
