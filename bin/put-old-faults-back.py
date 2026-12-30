#!/usr/bin/env python3
"""Do the tests in tests/plays notice the faults they are named for?

Puts one old fault back into the code at a time, runs its test, and takes the fault out again. A
fault nobody sees means a test that shows nothing. Run after changing a test or the rule behind it:

    bin/put-old-faults-back.py            all of them, some minutes
    bin/put-old-faults-back.py pin gone   only these

Needs a committed tree, since it edits the sources for as long as each test runs."""
import pathlib, re, signal, subprocess, sys

root = pathlib.Path(__file__).resolve().parent.parent
S, T, P = "src/server.rs", "src/torrent_engine.rs", "static/remote.html"
# name, file, the rule, the rule as it was before, the test
FAULTS = [
    ("own-subtitles", S, 'if crate::subtitles::has_embedded_track(src, "eng").await {', "if false {", "a_film_with_its_own_subtitles"),
    ("subtitle-wait", S, "VLC_SUB_WAIT: std::time::Duration = std::time::Duration::from_secs(8);",
     "VLC_SUB_WAIT: std::time::Duration = std::time::Duration::from_secs(300);", "a_subtitle_that_takes_long"),
    ("pause-after-check", T, "    if !is_wanted() && !t.is_paused() && session", "    if false && !t.is_paused() && session", "after_a_restart_nothing"),
    ("pin", S, "    let (Some(raw), Some(key)) = (pin.ih, pin.identity()) else {", "    let (Some(raw), Some(key)) = (None::<&str>, pin.identity()) else {", "a_search_meanwhile"),
    ("pin-file", S, '        Some(i) => format!("{}:{}", ih.to_ascii_lowercase(), i),', '        Some(_) => format!("{}:whole", ih.to_ascii_lowercase()),', "two_episodes_of_one_pack"),
    ("holes", S, "    logical_bytes > 0 && physical_bytes >= logical_bytes\n", "    logical_bytes > 0 && physical_bytes > 0\n", "a_file_with_holes"),
    ("poor-copy", S, "    have >= (want as f64 * MIN_BYPASS_SIZE_FRACTION) as u64\n", "    have > 0\n", "a_poor_copy"),
    ("gone", S, "    let stopped = reap_all_vlc_torrents(&state).await;", "    let stopped = 0;", "closing_vlc"),
    ("superseded", S, "    for tid in to_stop {\n        let st = state.clone();", "    for tid in to_stop.into_iter().take(0) {\n        let st = state.clone();", "only_the_last_of_two"),
    ("resume", S, "    let resume = if complete_on_disk {", "    let resume = if true || complete_on_disk {", "a_play_resumes_only"),
    ("rival", S, "        0 => true, // the caller has waited RIVAL_AFTER", "        0 => false,", "a_starved_source"),
    ("index-down", "src/search.rs", "Ok(v) if status.is_success() && v[\"streams\"].is_array() => {", "Ok(v) if status.is_success() => {", "when_the_index_is_down"),
    ("dead", T, "const METADATA_TIMEOUT: Duration = Duration::from_secs(20);", "const METADATA_TIMEOUT: Duration = Duration::from_secs(6000);", "a_dead_source_is_passed_by"),
    ("status-title", S, "        g.as_ref().map(|(_, t, i)| (t.clone(), i.clone()))\n    };\n    match &app_state.current", "        g.as_ref().filter(|(at, _, _)| at.elapsed().as_secs() < 30).map(|(_, t, i)| (t.clone(), i.clone()))\n    };\n    match &app_state.current", "a_film_from_the_disk_counts"),
    ("restart", T, "            if handle.is_paused() && !is_checking_files(&handle) {", "            if false && handle.is_paused() {", "a_restart_does_not_end"),
    ("browser-direct", S, 'matches!(target, "chromecast" | "phone")', 'matches!(target, "chromecast")', "an_episode_plays_in_the_browser"),
    ("last-minute", S, "if all_there || converted_to_the_end(&hls_dir) {", "if all_there {", "a_drag_forward"),
    ("cancel", P, "    S.vlcGen=(S.vlcGen||0)+1;\n    S.now.vlcNote=null; S.now.vlcErr=null;", "    S.now.vlcNote=null; S.now.vlcErr=null;", "cancel_means"),
    ("two-clicks", P, "  const gen = S.vlcGen = (S.vlcGen||0)+1;", "  const gen = S.vlcGen = 1;", "of_two_quick_clicks"),
    ("movies", P, 'if(S.mode==="movie" && /\\bs\\d{1,3}e\\d{1,3}\\b/i.test(q)) setMode("tv");', "", "typing_a_title"),
    ("speed", T, "live.download_speed.mbps * 1_048_576.0", "live.download_speed.mbps * 125_000.0", "the_speed_shown"),
]

signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))  # so that a stop, too, takes the fault out
chosen = sys.argv[1:]
unseen = 0
for name, file, rule, before, test in FAULTS:
    if chosen and name not in chosen:
        continue
    path = root / file
    source = path.read_text()
    if source.count(rule) != 1:
        print(f"{name:18} the rule is no longer in {file} as written here: bring this list up to date")
        unseen += 1
        continue
    path.write_text(source.replace(rule, before))
    try:
        r = subprocess.run(["nice", "cargo", "test", "--test", "plays", test], cwd=root, capture_output=True, text=True, timeout=400)
    finally:
        path.write_text(source)
    out = r.stdout + r.stderr
    why = re.search(r"panicked at [^\n]*\n([^\n]*)", out)
    verdict = "seen" if "... FAILED" in out else "NOT SEEN" if "test result: ok. 1" in out else "DID NOT RUN"
    unseen += verdict != "seen"
    print(f"{name:18} {verdict:11} {why[1][:130] if why else ''}", flush=True)
sys.exit(1 if unseen else 0)
