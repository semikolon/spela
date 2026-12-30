//! Plays from the page itself, in a real browser without a window: what a viewer types and clicks,
//! and the address the page then hands to VLC. `player.rs` is a copy of what the page asks for, and
//! a copy can drift; these cannot. Skipped where node or a browser is missing.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::player::Vlc;
use crate::world::*;
use crate::{uhd, E1};

struct Screen {
    node: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
    _profile: tempfile::TempDir,
}

/// Playwright's windowless build first, since it is no app at all.
fn browser() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let mut shells = vec![];
    for cache in ["Library/Caches/ms-playwright", ".cache/ms-playwright"] {
        for build in std::fs::read_dir(home.join(cache)).into_iter().flatten() {
            let build = build.ok()?.path();
            if !build.to_string_lossy().contains("headless_shell") {
                continue;
            }
            for inner in std::fs::read_dir(&build).into_iter().flatten().flatten() {
                shells.push(inner.path().join("chrome-headless-shell"));
                shells.push(inner.path().join("headless_shell"));
            }
        }
    }
    shells.sort();
    shells.reverse();
    shells.extend(
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
        ]
        .map(PathBuf::from),
    );
    shells.into_iter().find(|p| p.is_file())
}

impl Screen {
    fn at(w: &World) -> Option<Screen> {
        let node = Command::new("node").arg("--version").output();
        let (Ok(_), Some(browser)) = (node, browser()) else {
            eprintln!("skipped: no node or no browser here");
            return None;
        };
        let profile = tempfile::tempdir().unwrap();
        let mut node = Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/plays/screen.mjs"
            ))
            .arg(browser)
            .arg(profile.path())
            .arg(format!("{}/", w.base))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut s = Screen {
            to: node.stdin.take(),
            from: BufReader::new(node.stdout.take().unwrap()),
            node,
            _profile: profile,
        };
        assert_eq!(s.line()["ready"], json!(true));
        s.until("document.readyState==='complete' && !!document.querySelector('#q')");
        s.js("location.hash='#/search'");
        s.until("document.querySelector('#q').offsetParent!==null");
        Some(s)
    }

    fn line(&mut self) -> Value {
        let mut l = String::new();
        self.from.read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap_or_else(|_| panic!("the browser went away: {l:?}"))
    }

    fn js(&mut self, js: &str) -> Value {
        writeln!(self.to.as_mut().unwrap(), "{}", json!({ "js": js })).unwrap();
        let r = self.line();
        assert!(r["threw"].is_null(), "{js}: {}", r["threw"]);
        assert_eq!(r["faults"], json!([]), "the page itself failed");
        r["value"].clone()
    }

    fn until(&mut self, js: &str) -> Value {
        self.within(Duration::from_secs(60), js)
    }

    fn within(&mut self, patience: Duration, js: &str) -> Value {
        let began = Instant::now();
        loop {
            let v = self.js(js);
            if v != json!(false) && !v.is_null() {
                return v;
            }
            if began.elapsed() > patience {
                let shown = self.js("document.body.innerText");
                panic!("never came: {js}\non the screen: {shown}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Types a title. The page opens under Movies; an episode code moves it to TV.
    fn search(&mut self, what: &str) {
        self.type_in(what);
        self.until("!!document.querySelector('#searchOut .play, #searchOut .state .big')");
    }

    fn type_in(&mut self, what: &str) {
        self.js("(()=>{ window.__before=document.querySelector('#searchOut').innerHTML; const q=document.querySelector('#q'); q.focus(); q.select(); })()");
        writeln!(self.to.as_mut().unwrap(), "{}", json!({"type": what, "js": "true"})).unwrap();
        self.line();
        self.until(
            "document.querySelector('#searchOut').innerHTML!==window.__before
             && !document.querySelector('#searchOut .skeleton')",
        );
    }

    fn click(&mut self, what: &str) {
        self.until(&format!(
            "(()=>{{ const b=document.querySelector({what:?}); if(!b||b.disabled) return false; b.click(); return true; }})()"
        ));
    }

    fn row(&mut self, nr: usize) {
        self.js(&format!(
            "document.querySelectorAll('#searchOut .src')[{nr}].click()"
        ));
    }

    /// The addresses given to VLC so far.
    fn opened(&mut self) -> Vec<String> {
        serde_json::from_value(self.js("window.__opened")).unwrap()
    }

    fn opens(&mut self) -> String {
        self.until("window.__opened.length>0");
        self.opened().pop().unwrap()
    }
}

impl Drop for Screen {
    /// The end of its input is what tells node to close the browser. Killed outright it could not, and
    /// 49 browsers with 6 GB of memory were left running after a morning of these tests.
    fn drop(&mut self) {
        self.to = None;
        let began = Instant::now();
        while matches!(self.node.try_wait(), Ok(None)) {
            if began.elapsed() > Duration::from_secs(10) {
                let _ = self.node.kill();
                let _ = self.node.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// What the launcher does with the address: http again, and the playlist's own lines.
async fn vlc(address: &str) -> Vlc {
    let playlist = address.replacen("vlc://", "http://", 1);
    assert!(playlist.contains("/open.m3u?"), "{address}");
    Vlc::open(&crate::player::Handed { playlist, id: 0 }).await
}

fn good(name: &str, seeds: u32) -> Release {
    Release::of(
        name,
        film(Subs::English, Shape::Mkv, false),
        seeds,
        Swarm::Fast,
    )
}

fn dead(name: &str, seeds: u32) -> Release {
    Release::of(
        name,
        film(Subs::English, Shape::Mkv, true),
        seeds,
        Swarm::Nobody,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_browser_is_gone_when_the_test_is() {
    let mut w = World::new().await;
    w.start().await;
    let Some(s) = Screen::at(&w) else { return };
    let profile = s._profile.path().to_string_lossy().into_owned();
    let with_it = || {
        let all = Command::new("ps").args(["-axww", "-o", "command="]).output();
        let all = String::from_utf8_lossy(&all.unwrap().stdout).into_owned();
        all.lines().filter(|l| l.contains(&profile)).count()
    };
    assert!(with_it() > 1, "node and its browser");
    drop(s);
    assert_eq!(with_it(), 0, "nothing of it is left");
}

#[tokio::test(flavor = "multi_thread")]
async fn typing_a_title_and_pressing_play_opens_it_in_vlc() {
    let mut w = World::new().await;
    let e1 = w.release(E1, good(&uhd(1, "GRP"), 80)).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.search("Harbour Lights S01E01");
    s.click("#searchOut .play");
    let address = s.opens();
    assert!(address.contains(&e1.hash), "{address}");
    vlc(&address).await.watch(0, 20 * MIB, 3.).await;
    assert_eq!(s.opened().len(), 1, "opened once");
}

/// 6 September 2026: Cancel hid the panel and nothing else, and minutes later VLC opened by itself.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_means_that_nothing_opens() {
    let mut w = World::new().await;
    // Ready some ten seconds after the click, so well within the half minute waited below.
    let slow = Release::of(
        &uhd(1, "SLOW"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Slow(45),
    );
    w.release(E1, slow).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.search("Harbour Lights S01E01");
    s.click("#searchOut .play");
    s.click("#wCancel");
    std::thread::sleep(Duration::from_secs(30));
    assert_eq!(s.opened(), Vec::<String>::new());
    assert_eq!(
        s.js("document.querySelector('#warmpanel').classList.contains('on')"),
        json!(false)
    );
}

/// 5 August 2026: several taps each kept a wait of their own, and each opened VLC at its end.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_quick_clicks_the_second_opens() {
    let mut w = World::new().await;
    w.release(E1, good(&uhd(1, "FIRST"), 90)).await;
    let second = w.release(E1, good(&uhd(1, "SECOND"), 40)).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.search("Harbour Lights S01E01");
    s.row(0);
    s.row(1);
    let address = s.opens();
    assert!(address.contains(&second.hash), "{address}");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(s.opened().len(), 1);
}

/// 28 September 2026: another episode from the same pack replayed the one before it.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_episode_is_the_next_episode() {
    let mut w = World::new().await;
    let e1 = w.release(E1, good(&uhd(1, "GRP"), 80)).await;
    let e2 = w.release("tt9000001:1:2", good(&uhd(2, "GRP"), 80)).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    for (n, e) in [(1, &e1), (2, &e2)] {
        s.search(&format!("Harbour Lights S01E0{n}"));
        s.until(&format!(
            "document.querySelector('#searchOut').innerText.includes('Episode {n}')"
        ));
        s.click("#searchOut .play");
        s.until(&format!("window.__opened.length==={n}"));
        assert!(s.opens().contains(&e.hash));
        s.js("location.hash='#/search'");
        s.until("document.querySelector('#q').offsetParent!==null");
    }
}

/// The page walks on by itself, and says so.
#[tokio::test(flavor = "multi_thread")]
async fn the_page_walks_past_a_dead_source_and_says_so() {
    let mut w = World::new().await;
    w.release(E1, dead(&uhd(1, "DEAD"), 90)).await;
    let alive = w.release(E1, good(&uhd(1, "ALIVE"), 40)).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.search("Harbour Lights S01E01");
    s.click("#searchOut .play");
    s.until("/trying source|switching/.test(document.querySelector('#warmpanel')?.innerText||'')");
    assert!(s.opens().contains(&alive.hash));
}

/// When nothing can be played the viewer reads that, with a way back.
#[tokio::test(flavor = "multi_thread")]
async fn when_no_source_works_the_page_says_so() {
    let mut w = World::new().await;
    w.release(E1, dead(&uhd(1, "DEAD"), 90)).await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.search("Harbour Lights S01E01");
    s.click("#searchOut .play");
    s.click("#errBack");
    assert_eq!(s.opened(), Vec::<String>::new());
}

/// A copy filmed in a cinema never plays by itself: where there is nothing better the card has no
/// play button and says why, and a click on the row itself still plays it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cam_copy_plays_only_when_it_is_picked() {
    let mut w = World::new().await;
    let cam = w
        .release(
            "tt9000002",
            good("Paper.Moons.2026.1080p.HDCAM.x264-GRP", 90),
        )
        .await;
    w.start().await;
    let Some(mut s) = Screen::at(&w) else { return };
    s.type_in("Paper Moons");
    s.until("!!document.querySelector('#searchOut .src')");
    assert_eq!(
        s.js("!!document.querySelector('#searchOut .play')"),
        json!(false)
    );
    assert_eq!(
        s.js("!!document.querySelector('#searchOut .camnote')"),
        json!(true)
    );
    s.row(0);
    assert!(s.opens().contains(&cam.hash));
}

/// The start page leads back to what was left half seen.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_page_leads_back_to_a_half_seen_episode() {
    let mut w = World::new().await;
    w.release(E1, good(&uhd(1, "GRP"), 80)).await;
    w.start().await;
    let page = crate::player::Page::at(&w);
    for at in [60., 1200.] {
        Vlc::reports(&page, "Harbour Lights S01E01", "tt9000001", at, 2800.).await;
    }
    let Some(mut s) = Screen::at(&w) else { return };
    s.js("location.hash='#/home'");
    s.until("(document.querySelector('#continueRow')?.innerText||'').includes('Harbour Lights')");
}
