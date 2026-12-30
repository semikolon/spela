//! Plays, from the search to the picture, through the real server and a real swarm on this
//! machine. Each test is a play that once went wrong for a viewer, or could: its comment says
//! which. The unit tests know the parts; these know that the parts fit together.
//!
//! `cargo test --test plays`. Needs ffmpeg; skipped where it is missing.
#![cfg(unix)]

mod browser;
mod player;
mod screen;
mod world;

use std::time::Duration;

use player::{Page, Vlc, PROMPT};
use world::*;

const E1: &str = "tt9000001:1:1";

fn uhd(episode: u32, group: &str) -> String {
    format!("Harbour.Lights.S01E{episode:02}.2160p.WEB-DL.DDP5.1.H.265-{group}")
}

fn bytes(l: &Listed) -> Vec<u8> {
    std::fs::read(&l.file).unwrap()
}

/// The everyday play: a release nobody here has, from a good swarm.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_episode_starts_soon_and_is_the_right_one() {
    let mut w = World::new().await;
    let film = film(Subs::English, Shape::Mkv, false);
    let e1 = w
        .release(E1, Release::of(&uhd(1, "GRP"), film, 80, Swarm::Fast))
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(30))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(vlc.first_picture < PROMPT, "{:?}", vlc.first_picture);
    let (got, longest) = vlc.watch(0, 30 * MIB, 4.).await;
    assert!(
        got == bytes(&e1)[..got.len()],
        "not the bytes of the release he chose"
    );
    assert!(
        longest < Duration::from_secs(2),
        "stood still for {longest:?}"
    );
}

/// 30 December 2026: the whole film was on the disk, with English subtitles of its own. spela took
/// them out before it answered VLC, which reads all of a 24 GB file, twice at once: five minutes
/// of black screen.
#[tokio::test(flavor = "multi_thread")]
async fn a_film_with_its_own_subtitles_never_waits_for_them() {
    let mut w = World::new().await;
    w.slow_reads = Duration::from_secs(40);
    let r = Release::of(
        &uhd(1, "REMUX"),
        film(Subs::English, Shape::Mkv, false),
        14,
        Swarm::Nobody,
    );
    let e1 = w.release(E1, r).await;
    std::fs::copy(&e1.file, w.media().join(format!("{}.mkv", uhd(1, "REMUX")))).unwrap();
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(10))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(
        vlc.first_picture < Duration::from_secs(4),
        "{:?}",
        vlc.first_picture
    );
    let taken = w
        .tool_runs()
        .into_iter()
        .filter(|c| c.contains("-c:s srt"))
        .count();
    assert_eq!(
        taken,
        0,
        "nothing was to be taken out of the film: {:#?}",
        w.tool_runs()
    );
}

/// The same wait by another road: the film has no English of its own, so one is fetched and
/// aligned to it, which reads the whole film. VLC gets its picture anyway, and the next play the
/// subtitle.
#[tokio::test(flavor = "multi_thread")]
async fn a_subtitle_that_takes_long_is_there_for_the_next_play() {
    let mut w = World::new().await;
    w.slow_reads = Duration::from_secs(14);
    let r = Release::of(
        &uhd(1, "FRE"),
        film(Subs::French, Shape::Mkv, false),
        14,
        Swarm::Nobody,
    );
    let e1 = w.release(E1, r).await;
    std::fs::copy(&e1.file, w.media().join(format!("{}.mkv", uhd(1, "FRE")))).unwrap();
    let line = "1\n00:00:01,000 --> 00:00:03,000\nA line from the subtitle service, long enough to be one.\n\n";
    let subtitle: String = (0..20).map(|_| line).collect();
    w.outside
        .lock()
        .unwrap()
        .subtitles
        .insert(E1.into(), subtitle);
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(10))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(
        vlc.first_picture < Duration::from_secs(12),
        "{:?}",
        vlc.first_picture
    );
    tokio::time::sleep(Duration::from_secs(30)).await;
    let again = Vlc::open(&h).await;
    assert!(
        again.first_picture < Duration::from_secs(4),
        "{:?}",
        again.first_picture
    );
    let sub = again
        .extra_subtitle
        .expect("the subtitle, now that there has been time");
    assert!(sub.contains("A line from the subtitle service"), "{sub}");
}

/// 20 September 2026: an hour into waiting for one title, a tap on another ran a search, and the
/// other one opened. 5 September: the same through VLC's own reconnects.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_meanwhile_never_changes_what_plays() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, false);
    let e1 = w
        .release(
            E1,
            Release::of(&uhd(1, "GRP"), whole.clone(), 30, Swarm::Slow(160)),
        )
        .await;
    let other = Release::of(
        "Paper.Moons.2024.2160p.WEB-DL.H.265-GRP",
        whole,
        900,
        Swarm::Fast,
    );
    w.release(FILM_IMDB, other).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let id = page.row(&e1);
    page.poll(id).await;
    // The phone on the sofa looks for something else.
    let mut phone = Page::at(&w);
    phone.search("Paper Moons").await;
    let h = page.play(id, Duration::from_secs(30)).await.unwrap();
    let vlc = Vlc::open(&h).await;
    phone.search("Paper Moons").await;
    let (got, _) = vlc.watch(8 * MIB, 8 * MIB, 8.).await;
    assert!(
        got == bytes(&e1)[8 * MIB as usize..16 * MIB as usize],
        "another title's bytes"
    );
}

/// 28 September 2026: a season is one torrent, and the click on episode 2 replayed episode 1.
#[tokio::test(flavor = "multi_thread")]
async fn two_episodes_of_one_pack_are_two_films() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, false);
    let name = "Harbour.Lights.S01.2160p.WEB-DL.H.265-PACK";
    let part = |n: u32| {
        Release::of(&uhd(n, "PACK"), whole.clone(), 60, Swarm::Fast)
            .files
            .remove(0)
    };
    let files = vec![part(1), part(2)];
    let (two_name, two_film) = files[1].clone();
    let pack = Release {
        name: name.into(),
        files,
        wanted: 0,
        seeds: 60,
        swarm: Swarm::Fast,
    };
    let e1 = w.release(E1, pack).await;
    let e2 = w.also(
        "tt9000001:1:2",
        &e1,
        name,
        &two_name,
        1 - e1.index,
        &two_film,
        60,
    );
    w.start().await;
    let mut page = Page::at(&w);
    for (what, e) in [
        ("Harbour Lights S01E01", &e1),
        ("Harbour Lights S01E02", &e2),
    ] {
        page.search(what).await;
        let h = page
            .play(page.row(e), Duration::from_secs(30))
            .await
            .unwrap();
        let vlc = Vlc::open(&h).await;
        let (got, _) = vlc.watch(0, 8 * MIB, 20.).await;
        assert!(got == bytes(e)[..got.len()], "{what} played something else");
        Vlc::quits(&page, what).await;
    }
}

/// 27 August 2026: the best source had no peers, and the page waited on it for ever. The next one is
/// half its size, so no equal, and nothing was started beside it either.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_source_is_passed_by() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, false);
    let twice = film(Subs::English, Shape::Mkv, true);
    let dead = w
        .release(E1, Release::of(&uhd(1, "DEAD"), twice, 500, Swarm::Nobody))
        .await;
    let alive = w
        .release(E1, Release::of(&uhd(1, "ALIVE"), whole, 40, Swarm::Fast))
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    assert!(
        page.row(&dead) < page.row(&alive),
        "the dead one is listed first"
    );
    let h = page
        .play(page.row(&dead), Duration::from_secs(45))
        .await
        .unwrap();
    assert_eq!(h.id, page.row(&alive));
    let vlc = Vlc::open(&h).await;
    let (got, _) = vlc.watch(0, 4 * MIB, 20.).await;
    assert!(got == bytes(&alive)[..got.len()]);
}

/// 29 December 2026: the pick came in drops while an equal release beside it would have flown.
#[tokio::test(flavor = "multi_thread")]
async fn a_starved_source_gives_way_to_an_equal_one() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, false);
    let slow = w
        .release(
            E1,
            Release::of(&uhd(1, "SLOW"), whole.clone(), 500, Swarm::Slow(2)),
        )
        .await;
    let fast = w
        .release(E1, Release::of(&uhd(1, "FAST"), whole, 40, Swarm::Fast))
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&slow), Duration::from_secs(25))
        .await
        .unwrap();
    assert_eq!(h.id, page.row(&fast), "still on the one that starves");
    assert!(
        page.slowest_poll < Duration::from_secs(5),
        "a poll took {:?}",
        page.slowest_poll
    );
    Vlc::open(&h).await;
}

/// 5 November 2026: a restart in the middle of a film that was still downloading ended it.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_end_a_film_still_downloading() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, true),
        80,
        Swarm::Slow(90),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(40))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    let watching = tokio::spawn(async move { vlc.watch(0, 200 * MIB, 3.).await });
    tokio::time::sleep(Duration::from_secs(4)).await;
    w.restart().await;
    let (got, longest) = watching.await.expect("the film went on");
    assert!(
        got == bytes(&e1)[..got.len()],
        "other bytes after the restart"
    );
    assert!(
        longest < Duration::from_secs(15),
        "stood still for {longest:?}"
    );
}

/// 30 December 2026: after a restart nobody was watching, a season pack fetched 90 GB by itself.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_nothing_downloads_unasked() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Slow(100),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    page.play(page.row(&e1), Duration::from_secs(30))
        .await
        .unwrap();
    w.restart().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = on_disk(&w.media());
    tokio::time::sleep(Duration::from_secs(4)).await;
    let after = on_disk(&w.media());
    assert!(
        before < e1_size(&e1),
        "it was whole already, so this shows nothing"
    );
    assert_eq!(
        after,
        before,
        "{} MB came in with nobody watching",
        (after - before) / MIB
    );
}

fn e1_size(l: &Listed) -> u64 {
    std::fs::metadata(&l.file).unwrap().len()
}

fn on_disk_one(path: &std::path::Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).unwrap();
    if m.is_dir() {
        on_disk(path)
    } else {
        m.blocks() * 512
    }
}

/// Bytes really written below a folder, holes not counted.
fn on_disk(dir: &std::path::Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut sum = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let m = e.metadata().unwrap();
        sum += if m.is_dir() {
            on_disk(&e.path())
        } else {
            m.blocks() * 512
        };
    }
    sum
}

/// 15 October 2026: a file on the disk with its full length and holes in it was served as whole:
/// zeros where the film should be.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_holes_is_never_served_as_whole() {
    use std::io::{Seek, SeekFrom, Write};
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Fast,
    );
    let e1 = w.release(E1, r).await;
    let all = bytes(&e1);
    let mut f = std::fs::File::create(w.media().join(format!("{}.mkv", uhd(1, "GRP")))).unwrap();
    f.set_len(all.len() as u64).unwrap();
    f.write_all(&all[..20 * MIB as usize]).unwrap();
    let end = all.len() - 8 * MIB as usize;
    f.seek(SeekFrom::Start(end as u64)).unwrap();
    f.write_all(&all[end..]).unwrap();
    drop(f);
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(30))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    let (got, _) = vlc.watch(18 * MIB, 20 * MIB, 20.).await;
    let want = &all[18 * MIB as usize..38 * MIB as usize];
    assert!(got == want, "holes were served as film");
}

/// 5 September 2026: a small copy on the disk stood in for the good one he chose.
#[tokio::test(flavor = "multi_thread")]
async fn a_poor_copy_on_the_disk_does_not_replace_the_choice() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, true),
        80,
        Swarm::Fast,
    );
    let e1 = w.release(E1, r).await;
    let poor = film(Subs::English, Shape::Mkv, false);
    std::fs::copy(
        poor,
        w.media()
            .join("Harbour.Lights.S01E01.2160p.WEB-DL.DDP5.1.H.265-TINY.mkv"),
    )
    .unwrap();
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(30))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    let (got, _) = vlc.watch(0, 4 * MIB, 20.).await;
    assert!(got == bytes(&e1)[..got.len()], "the poor copy played");
}

/// 6 August 2026: a play resumed in the middle of a film that was not there yet, and never began.
/// With the whole film here it does resume.
#[tokio::test(flavor = "multi_thread")]
async fn a_play_resumes_only_where_there_is_film() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Slow(100),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    // Ten minutes into an episode of fifty, as told from another evening.
    Vlc::reports(&page, "Harbour Lights S01E01", SHOW_IMDB, 600., 3000.).await;
    page.search("Harbour Lights S01E01").await;
    let id = page.row(&e1);
    let h = page.play(id, Duration::from_secs(30)).await.unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(
        !vlc.options.iter().any(|o| o.starts_with("start-time")),
        "{:?}",
        vlc.options
    );
    vlc.watch(0, e1_size(&e1), 20.).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let h = page.play(id, Duration::from_secs(10)).await.unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(
        vlc.options.contains(&"start-time=600".to_string()),
        "{:?}",
        vlc.options
    );
}

/// 5 September 2026 and 25 October: VLC was closed, and the page went on showing the film while
/// the torrent went on downloading.
#[tokio::test(flavor = "multi_thread")]
async fn closing_vlc_ends_the_play_everywhere() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Slow(90),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(40))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    vlc.watch(0, 4 * MIB, 20.).await;
    let title = page.get("/status").await["vlc_stream_title"]
        .as_str()
        .expect("a film on the page")
        .to_string();
    Vlc::quits(&page, &title).await;
    assert!(page.get("/status").await["vlc_stream_title"].is_null());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = on_disk(&w.media());
    assert!(
        before < e1_size(&e1),
        "it was whole already, so this shows nothing"
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(on_disk(&w.media()), before, "still downloading");
}

/// 30 December 2026: a film served whole from the disk is one long request, so a minute in spela
/// looked idle, and a deploy restarted it.
#[tokio::test(flavor = "multi_thread")]
async fn a_film_from_the_disk_counts_as_playing_until_vlc_closes() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Nobody,
    );
    let e1 = w.release(E1, r).await;
    std::fs::copy(&e1.file, w.media().join(format!("{}.mkv", uhd(1, "GRP")))).unwrap();
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(10))
        .await
        .unwrap();
    Vlc::open(&h).await;
    tokio::time::sleep(Duration::from_secs(33)).await;
    let s = page.get("/status").await;
    assert_eq!(s["vlc_stream_title"], "Harbour Lights S01E01", "{s}");
}

/// 28 August 2026: an episode counts as watched when it ends, and the next one is offered.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_an_episode_leads_to_the_next() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, false),
        80,
        Swarm::Nobody,
    );
    let e1 = w.release(E1, r).await;
    std::fs::copy(&e1.file, w.media().join(format!("{}.mkv", uhd(1, "GRP")))).unwrap();
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(10))
        .await
        .unwrap();
    Vlc::open(&h).await;
    let title = "Harbour Lights S01E01";
    Vlc::reports(&page, title, SHOW_IMDB, 1200., 3000.).await;
    let half = page.get("/watched").await.to_string();
    assert!(
        !half.contains("Harbour Lights"),
        "watched after 20 of 50 minutes: {half}"
    );
    // Into the credits: watched, and the place is kept for whoever paused there.
    Vlc::reports(&page, title, SHOW_IMDB, 2900., 3000.).await;
    let kept = Vlc::open(
        &page
            .play(page.row(&e1), Duration::from_secs(10))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        kept.options.contains(&"start-time=2900".to_string()),
        "{:?}",
        kept.options
    );
    Vlc::reports(&page, title, SHOW_IMDB, 2998., 3000.).await;
    Vlc::quits(&page, title).await;
    let watched = page.get("/watched").await.to_string();
    assert!(watched.contains("Harbour Lights"), "{watched}");
    let mut again = Page::at(&w);
    again.search("Harbour Lights S01E01").await;
    let h = again
        .play(again.row(&e1), Duration::from_secs(10))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    assert!(
        !vlc.options.iter().any(|o| o.starts_with("start-time")),
        "a rewatch starts at the end"
    );
}

/// 5 August 2026: the index answered with a page of HTML, and the search went blank.
#[tokio::test(flavor = "multi_thread")]
async fn when_the_index_is_down_the_page_says_so() {
    let mut w = World::new().await;
    w.start().await;
    w.outside.lock().unwrap().index_down = Some(522);
    let page = Page::at(&w);
    let d = page
        .get("/search?q=Harbour%20Lights%20S01E01&target=vlc")
        .await;
    let error = d["error"].as_str().unwrap_or_else(|| panic!("{d}"));
    assert!(error.contains("temporarily unavailable"), "{error}");
}

/// 5 August 2026: three quick taps on three sources buffered all three and starved each other.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_last_of_two_plays_goes_on_downloading() {
    let mut w = World::new().await;
    let whole = film(Subs::English, Shape::Mkv, false);
    let one = w
        .release(
            E1,
            Release::of(&uhd(1, "ONE"), whole.clone(), 90, Swarm::Slow(90)),
        )
        .await;
    let e2 = w
        .release(
            "tt9000001:1:2",
            Release::of(&uhd(2, "TWO"), whole, 90, Swarm::Fast),
        )
        .await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&one), Duration::from_secs(40))
        .await
        .unwrap();
    Vlc::open(&h).await;
    page.search("Harbour Lights S01E02").await;
    let h = page
        .play(page.row(&e2), Duration::from_secs(30))
        .await
        .unwrap();
    let vlc = Vlc::open(&h).await;
    vlc.watch(0, e1_size(&e2), 30.).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = on_disk(&w.media());
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        before < e1_size(&one) + e1_size(&e2),
        "both were whole already, so this shows nothing"
    );
    assert_eq!(
        on_disk(&w.media()),
        before,
        "the first one is still downloading"
    );
}

/// 30 December 2026: an MP4 carries its index last, and reading about it meant reading all of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_mp4_with_its_index_last_starts_soon() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "MP4"),
        film(Subs::None, Shape::Mp4IndexLast, false),
        80,
        Swarm::Slow(200),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let h = page
        .play(page.row(&e1), Duration::from_secs(30))
        .await
        .unwrap();
    assert!(
        page.slowest_poll < Duration::from_secs(6),
        "a poll took {:?}",
        page.slowest_poll
    );
    let vlc = Vlc::open(&h).await;
    assert!(vlc.first_picture < PROMPT, "{:?}", vlc.first_picture);
}

/// April to 30 December 2026: megabytes were read as megabits, so the page said 0.5 MB/s of a
/// download at 4.
#[tokio::test(flavor = "multi_thread")]
async fn the_speed_shown_is_the_speed() {
    let mut w = World::new().await;
    let r = Release::of(
        &uhd(1, "GRP"),
        film(Subs::English, Shape::Mkv, true),
        80,
        Swarm::Slow(40),
    );
    let e1 = w.release(E1, r).await;
    w.start().await;
    let mut page = Page::at(&w);
    page.search("Harbour Lights S01E01").await;
    let id = page.row(&e1);
    let began = std::time::Instant::now();
    let mut shown = 0.;
    while began.elapsed() < Duration::from_secs(12) {
        shown = page.poll(id).await["speed_bps"].as_f64().unwrap_or(0.);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let real = 40e6 / 8.;
    assert!(
        (real * 0.4..real * 2.).contains(&shown),
        "{shown} bytes a second shown of {real}"
    );
}
