//! Plays in the browser (a phone, a tablet, another computer): the server converts the film as it
//! goes and the page plays the pieces. The Chromecast is fed the same way, by the same code; what
//! differs, the talk with the device itself, is not tested here.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::player::{picture, Page};
use crate::world::*;
use crate::{e1_size, uhd, E1};

/// `requestPlay` in the page: the play is a job, asked about once a second.
async fn play(page: &Page, body: Value) -> Value {
    let job = page.post("/play/start", body).await["job_id"]
        .as_u64()
        .expect("a job");
    let began = Instant::now();
    loop {
        let d = page.get(&format!("/play/jobs/{job}")).await;
        if d["done"] == json!(true) {
            return d["result"].clone();
        }
        assert!(
            began.elapsed() < Duration::from_secs(90),
            "the play never came to an end"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn in_browser(id: u64) -> Value {
    json!({"result_id": id, "target": "phone"})
}

/// ffmpegs that work for this world.
fn converting(w: &World) -> usize {
    let out = std::process::Command::new("pgrep")
        .args(["-f", &format!("ffmpeg.*{}", w.media().display())])
        .output();
    String::from_utf8_lossy(&out.unwrap().stdout)
        .lines()
        .count()
}

async fn on_disk_world() -> (World, Listed) {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, true),
        80,
        Swarm::Nobody,
    );
    let e1 = w.release(E1, r).await;
    std::fs::copy(&e1.file, w.media().join(format!("{}.mkv", uhd(1, "GRP")))).unwrap();
    w.start().await;
    (w, e1)
}

/// The everyday play in the browser, from a swarm.
#[tokio::test(flavor = "multi_thread")]
async fn an_episode_plays_in_the_browser_while_it_downloads() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, true),
        80,
        Swarm::Fast,
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let r = play(&page, in_browser(page.row(&e1))).await;
    assert!(r["error"].is_null(), "{r}");
    picture(&format!("{}/hls/master.m3u8", w.base), 0).await;
}

/// 4 July 2026 and before: Stop left ffmpeg running, and the next play met its leftovers.
/// 26 March: the ffmpegs that ended stayed as zombies.
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_the_conversion_and_the_next_play_is_clean() {
    let (w, e1) = on_disk_world().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let id = page.row(&e1);
    for round in 0..2 {
        let r = play(&page, in_browser(id)).await;
        assert!(r["error"].is_null(), "round {round}: {r}");
        picture(&format!("{}/hls/master.m3u8", w.base), 0).await;
        page.post("/stop", json!({})).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            converting(&w),
            0,
            "round {round}: ffmpeg goes on after Stop"
        );
        assert_eq!(page.get("/status").await["status"], "idle");
    }
}

/// 31 August 2026: dragging past what had been converted stalled the browser for good. A drag
/// there starts the conversion again from the place asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_drag_forward_starts_from_there() {
    let (w, e1) = on_disk_world().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let r = play(&page, in_browser(page.row(&e1))).await;
    assert!(r["error"].is_null(), "{r}");
    let r = page.post("/seek-retranscode", json!({"t": 50.0})).await;
    assert!(r["error"].is_null(), "{r}");
    let s = page.get("/status").await;
    let offset = s["current"]["ss_offset"]
        .as_f64()
        .or(s["ss_offset"].as_f64())
        .unwrap_or(-1.0);
    assert!((48.0..=50.0).contains(&offset), "{s}");
    picture(&format!("{}/hls/master.m3u8", w.base), 0).await;
}

/// 5 October 2026: a second tap while the first play was still getting ready left both at work.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_of_two_quick_taps_wins() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, true);
    let slow = w
        .release(
            E1,
            Release::of(&uhd(1, "SLOW"), whole.clone(), 500, Swarm::Slow(3)),
        )
        .await;
    let e2 = w
        .release(
            "tt9000001:1:2",
            Release::of(&uhd(2, "GRP"), whole, 80, Swarm::Fast),
        )
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    page.post("/play/start", in_browser(page.row(&slow))).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    page.search("Harbour Lights S01E02").await;
    let r = play(&page, in_browser(page.row(&e2))).await;
    assert!(r["error"].is_null(), "{r}");
    let title = page.get("/status").await.to_string();
    assert!(
        title.contains("S01E02") || title.contains("\"episode\":2"),
        "{title}"
    );
    picture(&format!("{}/hls/master.m3u8", w.base), 0).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = on_disk_of(&w, &slow);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        on_disk_of(&w, &slow),
        before,
        "the first one is still downloading"
    );
}

fn on_disk_of(w: &World, l: &Listed) -> u64 {
    let name = l
        .file
        .file_name()
        .unwrap()
        .to_string_lossy()
        .replace("English-true--", "");
    let stem = name.trim_end_matches(".mkv").replace('_', ".");
    let mut sum = 0;
    for e in std::fs::read_dir(w.media()).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().replace(['-', '_'], ".");
        if n.starts_with(&stem) {
            sum += crate::on_disk_one(&e.path());
        }
    }
    sum
}

/// 6 July 2026: the first source gave nothing, and the play stood there. It goes to the next.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_walks_past_a_dead_source_for_the_browser() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, true);
    let dead = w
        .release(
            E1,
            Release::of(&uhd(1, "DEAD"), whole.clone(), 500, Swarm::Nobody),
        )
        .await;
    let alive = w
        .release(E1, Release::of(&uhd(1, "ALIVE"), whole, 40, Swarm::Fast))
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let r = play(&page, in_browser(page.row(&dead))).await;
    assert!(r["error"].is_null(), "{r}");
    picture(&format!("{}/hls/master.m3u8", w.base), 0).await;
    assert!(crate::on_disk(&w.media()) > e1_size(&alive) / 10);
}
