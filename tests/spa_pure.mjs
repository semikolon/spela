#!/usr/bin/env node
// Tests for the web remote's PURE helpers.
//
// static/remote.html is ~206KB of logic and had zero tests, because it is deliberately a
// single no-build browser asset: there is no bundler to import from and most of it needs
// a DOM. That is a fine reason for the DOM-heavy parts to stay untested and a poor one
// for the pure policy functions, several of which encode real decisions — which episode a
// tap searches for, whether a note reads as stale, how a status maps to a colour.
//
// So this extracts the named function declarations by brace-matching and evaluates them in
// isolation. No bundler, no dependency, no change to how the SPA ships. It is wired into
// `cargo test` (see spa_pure_tests in server.rs) and SKIPS cleanly when node is absent, so
// one command still covers everything.
//
// Extraction is deliberately strict: a helper that stops being a top-level `function`
// declaration FAILS here rather than silently going untested.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const src = readFileSync(join(here, "..", "static", "remote.html"), "utf8");

function extract(name) {
  const re = new RegExp(`(^|\\n)\\s*function ${name}\\s*\\(`);
  const m = re.exec(src);
  if (!m) throw new Error(`helper ${name}() not found as a top-level function declaration`);
  const start = src.indexOf("function " + name, m.index);
  let i = src.indexOf("{", start);
  let depth = 0;
  for (; i < src.length; i++) {
    const c = src[i];
    if (c === "{") depth++;
    else if (c === "}") {
      depth--;
      if (depth === 0) return src.slice(start, i + 1);
    }
  }
  throw new Error(`unbalanced braces extracting ${name}()`);
}

const NAMES = ["episodeUnaired", "episodeWaitNote", "searchQueryFor", "statusTone", "noteAgeDays", "fmtRuntime", "prettyEp", "shelfName", "splitShelves", "tvNext", "epCode", "seriesStep", "liftBy"];
const bodies = NAMES.map(extract).join("\n");
const api = new Function(`${bodies}\nreturn {${NAMES.join(",")}};`)();

let failed = 0;
const eq = (got, want, what) => {
  const ok = JSON.stringify(got) === JSON.stringify(want);
  if (!ok) failed++;
  console.log(`  ${ok ? "ok  " : "FAIL"} ${what}${ok ? "" : ` — got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`}`);
};

// --- seriesStep: which episode the search card of a series offers next ----------------
{
  eq(api.epCode(1, 4), "S01E04", "episode code is padded");
  const next = { episode: "S01E05", name: "Shadow Warrior" };
  eq(api.seriesStep({ next }, "S01E04"), { episode: "S01E05", text: "Next for you: S01E05 · Shadow Warrior" }, "next episode by name");
  eq(api.seriesStep({ next }, "S01E05"), null, "the episode on the card is not offered again");
  eq(api.seriesStep({ next, resume: { episode: "S01E05", pct: 25 } }, "S01E04").text, "Continue S01E05 · 25% in", "an unfinished episode comes first");
  eq(api.seriesStep({ next: null, resume: null }, "S01E08"), null, "caught up: nothing to offer");
  eq(api.liftBy(700, 460, 500), 240, "a covered button is lifted clear of the panel");
  eq(api.liftBy(400, 460, 500), 0, "a button already clear does not move the page");
  eq(api.liftBy(700, 300, 150), 150, "never lifted under the header");
}
// --- splitShelves: named shelves on To Watch, films and series ----------------------
{
  const got = api.splitShelves(
    [{ title: "Laura", oldie: true }, { title: "Arrival" }, { title: "Seen", oldie: true, watched: true }],
    [{ title: "Broen", shelf: "Nordic crime and noir" }, { title: "Legion" }]);
  eq([...got.shelves.keys()], ["Great oldies", "Nordic crime and noir"], "the flag and a named shelf both count");
  eq(got.shelves.get("Great oldies").map(x => x.title), ["Laura"], "a watched title leaves its shelf");
  eq(got.shelves.get("Nordic crime and noir")[0].media_type, "tv", "a shelved series stays a series");
  eq([got.rest.movies.map(x => x.title), got.rest.series.map(x => x.title)], [["Arrival"], ["Legion"]], "the rest keeps its list");
  eq(api.splitShelves(undefined, undefined).shelves.size, 0, "missing lists give no shelves");
}

// --- tvNext: where a TV remote's arrow leads ---------------------------------------
{
  const box=(left,top,width=100,height=100)=>({left,top,width,height,right:left+width,bottom:top+height});
  const from=box(0,0), right=box(120,0), below=box(0,120), farRight=box(400,0), diagonal=box(120,120);
  const all=[right,below,farRight,diagonal];
  eq(api.tvNext(from,all,"right"), 0, "right goes to the nearest in the same row");
  eq(api.tvNext(from,all,"down"), 1, "down stays in the column");
  eq(api.tvNext(from,all,"left"), -1, "nothing lies to the left");
  eq(api.tvNext(box(400,200),[box(0,0),box(380,0)],"up"), 1, "up picks the box above, not the far corner");
  eq(api.tvNext(box(0,0,976,40),[box(10,60,300,70),box(312,60,40,70)],"down"), 0, "down from a wide heading lands on the card, not the tick beside it");
}

// --- searchQueryFor: the fix for the Furious poster mismatch ---------------------
// A row that taps through to search already knows the year. Without it the shared scorer
// falls back on vote count and a brand-new title loses to an older one of the same name.
eq(api.searchQueryFor({ title: "Furious", year: 2026 }), "Furious 2026", "year is appended");
eq(api.searchQueryFor({ title: "Shrinking", year: "2023–present" }), "Shrinking 2023",
   "a year RANGE contributes only its first four digits");
eq(api.searchQueryFor({ title: "The Matrix" }), "The Matrix", "no year known → bare title");
eq(api.searchQueryFor({ title: "X", year: "" }), "X", "empty year is not appended");
eq(api.searchQueryFor({ title: "X", year: "unknown" }), "X", "unparseable year is not appended");
eq(api.searchQueryFor({}), "", "a shapeless item must not throw");
eq(api.searchQueryFor(null), "", "null item must not throw");

// --- statusTone: colour carries the verdict faster than the word ------------------
eq(api.statusTone("Cancelled"), "bad", "cancelled reads as bad");
eq(api.statusTone("Ended"), "done", "ended is neutral, not bad — it finished on its terms");
eq(api.statusTone("Renewal undecided"), "warn", "undecided is genuinely unresolved");
eq(api.statusTone("Returning"), "good", "returning is good");
eq(api.statusTone("Something else"), "good", "an unknown status must not read as a warning");

// --- noteAgeDays: drives whether stale intel is labelled as stale -----------------
eq(api.noteAgeDays(null), null, "no date → no opinion");
eq(api.noteAgeDays("not-a-date"), null, "unparseable date → no opinion, never NaN");
const days = api.noteAgeDays(new Date(Date.now() - 10 * 86400000).toISOString().slice(0, 10));
eq(days >= 9 && days <= 11, true, "a ten-day-old note measures about ten days");

// --- fmtRuntime / prettyEp: display-only, but wrong output is user-visible ---------
eq(api.fmtRuntime(136), "2h 16m", "a feature renders as hours and minutes");
eq(api.fmtRuntime(45), "45 min", "under an hour reads as minutes");
eq(api.fmtRuntime(120), "2h", "an exact hour count omits the trailing 0m");
eq(api.fmtRuntime(59), "59 min", "just under the hour boundary");
eq(api.fmtRuntime(60), "1h", "exactly the boundary crosses to hours");
eq(api.fmtRuntime(0), "", "zero runtime renders as nothing rather than '0m'");
eq(api.prettyEp("S01E01"), "S01E01", "a well-formed marker passes through");

// --- fmtRunway: the replacement for percent-downloaded ------------------------------
// NOTE 2026-08-31: this block used to sit AFTER the process.exit() below, so not one of
// these six assertions had ever executed — a test file that reported ALL PASS while
// silently skipping its own tail. Moved above the exit. Same shape as the "a detector
// that never fires looks exactly like one that works" rule.
const RW = new Function(extract("fmtRunway") + "\nreturn fmtRunway;")();
eq(RW(null), "", "no measurement → say nothing rather than zero");
eq(RW(30), "under a minute", "the about-to-stall case says so plainly");
eq(RW(59), "under a minute", "just under the boundary");
eq(RW(420), "~7 min", "the Silo case: 7 minutes, which is what 32% actually meant");
eq(RW(3600), "~1h 0m", "an hour reads as hours");
eq(RW(4500), "~1h 15m", "over an hour keeps the minutes");

// --- iosVlcUrls: the two schemes handed to VLC-iOS, in try order --------------------
// Both are registered by VLC-iOS (its own Info.plist lists `vlc` and `vlc-x-callback`).
// The documented x-callback form leads; the undocumented short form is the fallback.
const VU = new Function(extract("iosVlcUrls") + "\nreturn iosVlcUrls;")();
const forms = VU("http://spela.home/vlc/1/open.m3u?al=eng");
eq(forms.length, 2, "two forms to try, so a failure has somewhere to go");
eq(forms[0].url.startsWith("vlc-x-callback://x-callback-url/stream?url="), true,
   "the DOCUMENTED form leads: path `stream`, parameter `url`");
eq(forms[0].url.includes("%3A%2F%2F"), true,
   "the inner url is percent-escaped, or it breaks the outer scheme");
eq(forms[0].url.includes("?al=eng"), false,
   "the inner query must be escaped too, not left to split the outer one");
eq(forms[1].url, "vlc://spela.home/vlc/1/open.m3u?al=eng",
   "the fallback is the bare form the Mac handler already uses");
eq(forms.every(f => f.label && !/vlc-x-callback|vlc:\/\//.test(f.label)), true,
   "labels are human-readable, since they are offered to Fredrik in a toast");

// --- the source walk's note: announced in the loading panel ---------------------------
// The server walks down the ranked sources when one is dead and reports each switch in
// /progress `note`. Two things have to hold for the viewer to see it: the poll must take
// the note even when no warm-up is published (between two sources there is none), and the
// Chromecast panel must draw it. Both functions need a DOM or the network in the page, so
// they run here against stubs.
function extractFrom(marker) {
  const start = src.indexOf(marker);
  if (start < 0) throw new Error(`${marker} not found`);
  let i = src.indexOf("{", start);
  let depth = 0;
  for (; i < src.length; i++) {
    if (src[i] === "{") depth++;
    else if (src[i] === "}" && --depth === 0) return src.slice(start, i + 1);
  }
  throw new Error(`unbalanced braces extracting ${marker}`);
}
const mkPoll = (answer, S, onRender) =>
  new Function("api", "S", "renderWarmPanel",
    extractFrom("async function pollWarmup") + "\nreturn pollWarmup;")(
    async () => { if (answer instanceof Error) throw answer; return answer; }, S, onRender);

{
  const NOTE = "Source 1 did not deliver, trying source 2…";
  let renders = 0;
  const S = { now: { warming: true, note: null, warmup: { active: true, phase: "connecting" } } };
  await mkPoll({ active: false, note: NOTE }, S, () => renders++)();
  eq(S.now.note, NOTE, "a note arriving between two sources is taken");
  eq(S.now.warmup, null, "…and the dead source's last frame is dropped");
  eq(renders, 1, "…and the panel is redrawn once");

  await mkPoll({ active: false, note: NOTE }, S, () => renders++)();
  eq(renders, 1, "the same note again does not redraw an idle panel");

  const live = { active: true, phase: "downloading", note: NOTE };
  await mkPoll(live, S, () => renders++)();
  eq(S.now.warmup === live && renders === 2, true, "an active frame is shown, note kept");
  eq(S.now.note, NOTE, "the note survives into the next source's warm-up");

  await mkPoll({ active: false, note: null }, S, () => renders++)();
  eq(S.now.note, null, "the server clearing the note clears it here");

  const before = JSON.stringify(S.now);
  await mkPoll(new Error("offline"), S, () => renders++)();
  eq(JSON.stringify(S.now), before, "an unreachable server changes nothing");
}

{
  const NOTE = "Source 2 did not deliver, trying source 3…";
  const draw = (now) => {
    const root = { classList: { remove() {} }, innerHTML: "" };
    const stubs = {
      $: sel => (sel === "#warmpanel" ? root : null),
      S: { now },
      qualityLabel: () => "", warmBar: () => "<bar>", fmtSpeed: () => "1.2 MB/s",
      fmtRunway: () => "~7 min", esc: v => String(v), posterSrc: v => v, ic: () => "",
      api: async () => ({}), endWarming: () => {},
      smallerCopyOffer: () => now.__offer || null, sourceShort: r => r.quality + " · " + r.size,
      stepDownTo: () => {},
    };
    const names = Object.keys(stubs);
    new Function(...names, extract("renderWarmPanel") + "\nreturn renderWarmPanel;")(
      ...names.map(n => stubs[n]))();
    return root.innerHTML;
  };
  const cast = draw({ note: NOTE, warmupData: { title: "T" },
    warmup: { active: true, phase: "downloading", torrent: { percent: 3, speed_bps: 1, peers: 2 } } });
  eq(cast.includes("wpnote") && cast.includes(NOTE), true,
     "the Chromecast panel shows the note next to the progress, not instead of it");
  eq(cast.includes("Downloading"), true, "…and the progress line is still there");
  eq(draw({ note: null, warmupData: { title: "T" }, warmup: null }).includes("wpnote"), false,
     "no note, no line");
  eq(draw({ note: NOTE, warmupData: { title: "T" }, warmup: { active: true, vlc: true, pct: 10 } })
       .includes("wpnote"), false,
     "the VLC panel has its own note and does not draw this one");
  // After a switch the VLC panel keeps the new source's progress and says why in a
  // line of its own. It used to replace the progress for the rest of the wait.
  const sw = draw({ vlcNote: "Source 3 stopped delivering — trying source 4…", warmupData: { title: "T" },
    warmup: { active: true, vlc: true, pct: 10, waitReason: "Filling the opening buffer" } });
  eq(sw.includes("Buffering for VLC") && sw.includes("trying source 4") && sw.includes("<bar>"), true,
     "a VLC source switch is a note beside the progress, not a replacement for it");
  eq(sw.includes("wSmaller"), false, "no offer, no button");
  const off = draw({ __offer: { id: 21, quality: "1080p", size: "1.75 GB" }, warmupData: { title: "T" },
    warmup: { active: true, vlc: true, pct: 10 } });
  eq(off.includes("wSmaller") && off.includes("Smaller copy · 1080p · 1.75 GB"), true,
     "an offer draws a button naming the copy it plays");
}

// --- smallerSource: the copy offered when a wait stalls ------------------------------
// Pachinko S01E02 for VLC, 2026-12-04: a 4K from a 4-seed swarm buffered for many
// minutes. The offer is the best-ranked source one resolution down, with seeds.
{
  const fns = ["isMarked", "resRank", "sizeBytes", "sourceShort", "smallerSource"].map(extract).join("\n");
  const P = new Function(fns + "\nreturn {resRank,sizeBytes,sourceShort,smallerSource};")();
  eq([P.resRank({ quality: "4k HDR" }), P.resRank({ quality: "1080p" }), P.resRank({ quality: "720p" }),
      P.resRank({ quality: "WEBRip", title: "X.S01E02.KOREAN.WEBRip.x264.mp4" }),
      P.resRank({ quality: "Torrentio", title: "X.2160p.WEB.mkv" })], [3, 2, 1, -1, 3],
     "resolution is read from the label, then the file name");
  eq([P.sizeBytes("9.32 GB"), P.sizeBytes("567.61 MB"), P.sizeBytes("")], [9.32e9, 567.61e6, null], "sizes parse");
  eq(P.sourceShort({ quality: "4k HDR", size: "9.32 GB" }), "4K · 9.32 GB", "short form names resolution and size");
  const shot = [
    { id: 1, quality: "4k HDR", size: "9.32 GB", seeds: 4 },
    { id: 2, quality: "4k HDR", size: "9.04 GB", seeds: 1 },
    { id: 3, quality: "1080p", size: "4.51 GB", seeds: 0 },
    { id: 4, quality: "1080p", size: "3.95 GB", seeds: 7, dub: ["ES"] },
    { id: 5, quality: "1080p", size: "1.75 GB", seeds: 42 },
    { id: 6, quality: "720p", size: "278.54 MB", seeds: 33 },
  ];
  const pick = (cur, tried, marked) => (P.smallerSource(shot, cur, new Set(tried || []), marked) || {}).id;
  eq(pick(1), 5, "from a 4K: the first 1080p with seeds, skipping a dead one and a dub");
  eq(pick(2, [1]), 5, "the same from the second 4K");
  eq(pick(5), 6, "from a 1080p: one resolution down");
  eq(pick(5, [6]), undefined, "nothing left below → no offer");
  eq(pick(1, [5]), 6, "the seeded 1080p already tried → a seeded 720p beats a 1080p with none");
  eq(pick(1, [5, 6]), 3, "nothing seeded left → the best-ranked lower copy all the same");
  eq(pick(1, [5, 6], true), 4, "a play that started on a marked row may be offered one");
  const flat = [{ id: 1, quality: "1080p", size: "8.17 GB", seeds: 3 }, { id: 2, quality: "1080p", size: "6 GB", seeds: 9 },
                { id: 3, quality: "1080p", size: "2.2 GB", seeds: 9 }];
  eq((P.smallerSource(flat, 1, new Set(), false) || {}).id, 3,
     "at the lowest resolution listed: a file under 60 % of the size, not a near-twin");
  const W = new Function(extract("isMarked") + extract("withResult") + "\nreturn withResult;")();
  eq(W({ result_id: 1, allow_marked: true, title: "P" }, { id: 5 }), { result_id: 5, title: "P" },
     "a move onto an unmarked source drops allow_marked");
  eq(W({ result_id: 1 }, { id: 4, dub: ["ES"] }), { result_id: 4, allow_marked: true },
     "a move onto a marked source carries it");
}

// --- onDiskOffer: a complete copy on disk is stated on the card ----------------------
// Play best stays best picture. A copy on disk that is not the best source is never
// played in its place silently and never hidden either: the card shows it and the viewer
// picks. Until 2026-10-03 it was only visible inside the collapsed source list.
{
  const offer = new Function(extract("onDiskOffer") + "\nreturn onDiskOffer;")();
  const film = [
    { id: 1, quality: "1080p", size: "7.35 GB" },
    { id: 2, quality: "1080p", size: "5.88 GB", partial_pct: 40 },
    { id: 4, quality: "1080p", size: "1.76 GB", partial_pct: 100 },
    { id: 5, quality: "1080p", size: "1.76 GB", partial_pct: 100 },
  ];
  eq(offer(film), { id: 4, isBest: false, playsInstead: true, what: "1080p · 1.76 GB", best: "1080p · 7.35 GB" },
     "a complete copy at the best source's resolution is what ▶ plays (2026-11-27)");
  eq(offer([{ id: 1, quality: "2160p", size: "20 GB" }, film[2]]).playsInstead, false,
     "a 1080p on disk does not replace a 4K pick; it stays a button");
  eq(offer([film[0], { ...film[2], dub: ["RU"] }]).playsInstead, false,
     "a dub on disk never replaces the pick");
  eq(offer([{ id: 1, quality: "2160p", size: "20 GB", partial_pct: 100 }, film[2]]).isBest, true,
     "when the best source is the one on disk, there is nothing to choose");
  eq(offer([film[0], film[1]]), null, "a partial download is not a copy on disk");
  eq(offer([film[0]]), null, "nothing on disk, nothing said");
  eq(offer([]), null, "an empty list must not throw");
  eq(offer(null), null, "a missing list must not throw");
  eq(offer([{ id: 1 }, { id: 2, partial_pct: 100 }]),
     { id: 2, isBest: false, playsInstead: false, what: "", best: "" },
     "missing quality and size leave the labels empty rather than 'undefined'");
}

// --- noReleaseNotice + nextVlcSource: a marked result never plays by itself -------------
// The ranker puts a cam copy, and a release of a different film, below every real source
// that can play, so the best source is marked only when nothing real exists. Then there is
// no release yet: ▶ is withheld and the card says so. The rotation past dead sources must
// not reach a marked result either.
{
  const camNotice = new Function(extract("noReleaseNotice") + "\nreturn noReleaseNotice;")();
  eq(/^No release yet/.test(camNotice([{ id: 1, cam: true }, { id: 2 }]) || ""), true,
     "only cam copies: 'No release yet', which is what replaces the play button");
  eq(camNotice([{ id: 1 }, { id: 2, cam: true }]), null, "a real source leads: nothing to say");
  eq(camNotice([]), null, "an empty list must not throw");
  eq(camNotice(null), null, "a missing list must not throw");
  eq(/1994/.test(camNotice([{ id: 1, other_year: 1994 }]) || ""), true,
     "the only source is another film: the notice names its year");
  // A dub, as the server sends it: `dub` lists the languages it is tagged for, and is an
  // EMPTY list for a release that says only DUBBED. An empty list is still a mark.
  eq(/^Only dubbed copies/.test(camNotice([{ id: 1, dub: ["RU"] }, { id: 2, dub: [] }]) || ""), true,
     "only dubs: the play button is withheld and the card says why");
  eq(/^Only dubbed copies/.test(camNotice([{ id: 1, dub: [] }]) || ""), true,
     "a release that says only DUBBED is a dub too");
  eq(camNotice([{ id: 1 }, { id: 2, dub: ["RU"] }]), null, "the original leads: nothing to say");
  const isMarked = new Function(extract("isMarked") + "\nreturn isMarked;")();
  eq([isMarked({ dub: ["RU"] }), isMarked({ dub: [] }), isMarked({}), isMarked(null)],
     [true, true, false, false], "a dub is marked whether or not its language is named");

  // A film that is not out yet. The date is Street Fighter's, as TMDB gave it on 2026-10-04.
  const unreleasedNote = new Function(extract("fmtDate") + extract("unreleasedNote") + "\nreturn unreleasedNote;")();
  const oct4 = Date.UTC(2026, 9, 4, 12);
  eq(/^Not released yet · out Oct 13/.test(unreleasedNote({ release_date: "2026-10-13" }, oct4) || ""), true,
     "a release date ahead of today is announced with its date");
  eq(unreleasedNote({ release_date: "2026-10-04" }, oct4), null, "out today is out");
  eq(unreleasedNote({ release_date: "2026-09-30" }, oct4), null, "a released film says nothing");
  eq(unreleasedNote({}, oct4), null, "a series has no release date: nothing to say");
  eq(unreleasedNote(null, oct4), null, "a missing show must not throw");
  eq(unreleasedNote({ release_date: "soon" }, oct4), null, "an unreadable date is not a future one");

  const next = new Function(extract("nextVlcSource") + "\nreturn nextVlcSource;")();
  const shot = [{ id: 1 }, { id: 2 }, { id: 3, cam: true }, { id: 4, cam: true }, { id: 5 }];
  eq(next(shot, 1, false), 2, "the next real source");
  eq(next(shot, 2, false), 5, "cam copies are stepped over, not played");
  eq(next(shot, 5, false), null, "the end of the list");
  eq(next([{ id: 1 }, { id: 2, cam: true }], 1, false), null,
     "real sources exhausted and only cams remain: the rotation ends");
  eq(next(shot, 3, true), 4, "a rotation that started on a cam may try the next one");
  eq(next([{ id: 1 }, { id: 2, other_year: 1994 }, { id: 3 }], 1, false), 3,
     "a release of a different film is stepped over like a cam");
  eq(next([{ id: 1 }, { id: 2, dub: ["RU"] }, { id: 3, dub: [] }, { id: 4 }], 1, false), 4,
     "a dub is stepped over like a cam, with or without a named language");
  eq(next(null, 1, false), null, "a missing list must not throw");
}

// --- The "spela unreachable" banner: a verdict from a probe, not from a failed request ---
// The banner used to be set by whichever request last failed and cleared by whichever next
// succeeded. On 2026-10-03 a search crashed its handler: directly that read as "unreachable"
// while the server answered everything else, and through the proxy it arrived as HTTP 502,
// parsed to {} and drew an empty result. These run the real client against a scripted fetch.
{
  // `extract` matches plain declarations only; the client is mostly async.
  const extractAny = (name) => {
    const m = new RegExp(`(^|\\n)(async\\s+)?function ${name}\\s*\\(`).exec(src);
    if (!m) throw new Error(`helper ${name}() not found as a top-level function declaration`);
    const start = src.indexOf("function " + name, m.index);
    // Skip the parameter list first: `api(path,{method="GET",…}={})` has braces of its
    // own, and matching from the first `{` would stop at the end of that default.
    let p = src.indexOf("(", start), parens = 0;
    for (; p < src.length; p++) {
      if (src[p] === "(") parens++;
      else if (src[p] === ")" && --parens === 0) break;
    }
    let depth = 0;
    for (let i = src.indexOf("{", p); i < src.length; i++) {
      if (src[i] === "{") depth++;
      else if (src[i] === "}" && --depth === 0) {
        return (m[2] ? "async " : "") + src.slice(start, i + 1);
      }
    }
    throw new Error(`unbalanced braces extracting ${name}()`);
  };
  const CLIENT = ["setBanner", "isGatewayDown", "requestFailure", "probeOnce", "probeServer",
    "markReachable", "markUnreachable", "scheduleRecover", "recheckNow", "api"];
  const body = CLIENT.map(extractAny).join("\n");

  // `script(url)` returns a status number, a {status, json} pair, or throws.
  const boot = (script, doc = { hidden: false }) => {
    const log = { bannerOn: false, bannerMsg: "", routed: 0, probes: 0 };
    const banner = { classList: { toggle: (_c, on) => { log.bannerOn = on; } } };
    const msg = { set textContent(v) { log.bannerMsg = v; } };
    const $ = (sel) => (sel === "#banner" ? banner : msg);
    const fetch = async (url, opts = {}) => {
      if (url === "/status") log.probes++;
      const out = script(url, opts);
      const status = typeof out === "number" ? out : out.status;
      const json = typeof out === "number" ? {} : out.json;
      return {
        ok: status >= 200 && status < 300, status,
        json: async () => { if (json === undefined) throw new Error("not json"); return json; },
      };
    };
    const env = new Function("fetch", "$", "route", "pollNow", "document", `
      let reachable=true, probing=null, recoverT=null;
      const PROBE_TIMEOUT_MS=200, PROBE_RETRY_MS=1, RECOVER_EVERY_MS=5;
      ${body}
      return { api, recheckNow, reachable: () => reachable, armed: () => recoverT !== null };
    `)(fetch, $, () => { log.routed++; }, () => {}, doc);
    return { ...env, log };
  };
  const netErr = () => { throw new TypeError("Failed to fetch"); };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  // One request dies, the server is fine: no banner, and the caller is told which it was.
  {
    const c = boot((url) => (url === "/status" ? 200 : netErr()));
    const d = await c.api("/search?q=x");
    eq([d.failed, c.log.bannerOn, c.reachable()], [true, false, true],
       "a dropped request with a healthy server is that request's failure, not 'unreachable'");
  }
  // The same crash seen through the proxy: HTTP 502 on the request, /status still answers.
  {
    const c = boot((url) => (url === "/status" ? 200 : 502));
    const d = await c.api("/search?q=x");
    eq([d.failed, /HTTP 502/.test(d.error), c.log.bannerOn], [true, true, false],
       "a 502 on one request is reported with its status and raises no banner");
  }
  // The server really is gone, directly: every fetch fails.
  {
    const c = boot(netErr);
    let threw = false;
    try { await c.api("/home"); } catch { threw = true; }
    eq([threw, c.log.bannerOn, c.log.probes, c.armed()], [true, true, 2, true],
       "no answer from the probe either (two attempts): banner on, recovery armed");
  }
  // The server really is gone, behind the proxy: 502 on everything, the probe included.
  // This is the case that used to draw an empty page with no banner at all.
  {
    const c = boot(() => 502);
    let threw = false;
    try { await c.api("/home"); } catch { threw = true; }
    eq([threw, c.log.bannerOn], [true, true],
       "a gateway status on the probe too means the server is down: banner on");
  }
  // It comes back by itself: no tap needed, and the view is redrawn once.
  {
    let up = false;
    const c = boot(() => (up ? 200 : netErr()));
    try { await c.api("/home"); } catch {}
    up = true;
    await sleep(60);
    eq([c.log.bannerOn, c.reachable(), c.armed(), c.log.routed], [false, true, false, 1],
       "the recovery probe clears the banner, stops its own timer and redraws the view");
  }
  // While the tab is hidden nothing keeps probing; returning to it checks at once.
  {
    let up = false;
    const doc = { hidden: true };
    const c2 = boot(() => (up ? 200 : netErr()), doc);
    try { await c2.api("/home"); } catch {}
    await sleep(40);
    const probesWhileHidden = c2.log.probes;
    await sleep(40);
    eq([c2.log.probes === probesWhileHidden, c2.armed(), c2.log.bannerOn], [true, false, true],
       "a hidden tab stops probing and keeps the banner");
    up = true; doc.hidden = false;
    await c2.recheckNow();
    eq([c2.log.bannerOn, c2.log.routed], [false, 1], "coming back to the tab re-checks at once");
  }
  // An aborted request is the user's own doing: no probe, no banner.
  {
    const c = boot(() => { const e = new Error("aborted"); e.name = "AbortError"; throw e; });
    let name = "";
    try { await c.api("/search?q=x"); } catch (e) { name = e.name; }
    eq([name, c.log.probes, c.log.bannerOn], ["AbortError", 0, false],
       "an aborted request is rethrown untouched");
  }
  // Ordinary answers pass straight through, error bodies included.
  {
    const c = boot((url) => (url.startsWith("/search")
      ? { status: 200, json: { error: "No results" } } : { status: 200, json: { ok: 1 } }));
    eq(await c.api("/search?q=x"), { error: "No results" }, "the server's own JSON error is passed through");
    eq((await c.api("/x")).failed, undefined, "a normal answer carries no failure flag");
  }
  // A 500 that is not JSON is that request failing, and is said so rather than read as {}.
  {
    const c = boot((url) => (url === "/status" ? 200 : { status: 500 }));
    const d = await c.api("/play");
    eq([d.failed, c.log.bannerOn], [true, false], "a non-JSON 500 is a request failure, not an empty answer");
  }
}

// A new 4K buffer must not inherit a previous player's 1080p decoder report.
{
  const S = {vlcGen: 1, now: {vlc: true, q: {width: 1920, height: 1080},
    vres: "1920x1080", vcodec: "h264", openPct: 90}};
  const reset = new Function("S", extract("resetSourceQuality")+";return resetSourceQuality;")(S);
  const label = new Function("S", ["qualityLabel", "resLabel", "shortCodec", "mbps"].map(extract).join("\n")+
    ";return qualityLabel;")(S);
  reset({quality: "2160p"});
  eq([label(null), S.now.sourceQuality, S.now.openPct], ["", "2160p", null],
    "new source clears old measured quality and progress, retaining only its own release label");
  S.now.q = {width: 3840, height: 2160, codec: "hevc"};
  eq(label(null).includes("4K") || label(null).includes("2160p"), true,
    "fresh file probe replaces provisional source quality");
  reset({quality: "1080p"});
  eq([label(null), S.now.sourceQuality], ["", "1080p"], "rotation also clears the previous source probe");

  let finish;
  const ready = new Function("S", "api", "pinQuery", "takeStepDown", extractFrom("async function vlcWaitReady")+
    ";return vlcWaitReady;")(S, () => new Promise(resolve => {finish=resolve;}), () => "", () => null);
  const pending = ready(1, 1, null);
  S.vlcGen=2;
  finish({quality:{width:1920}, ready:true, open_pct:95});
  eq(await pending, "superseded", "an old readiness response is discarded");
  eq([S.now.q, S.now.openPct], [null, null], "discarded readiness cannot restore stale quality or progress");

  for(const delayed of ["/status", "/api/position"]){
    S.now.vlc=true; S.now.vlcTitle="Example";
    let resolvePoll;
    const poll = new Function("S", "api", extractFrom("async function pollVlc")+";return pollVlc;")(
      S, url => url.startsWith(delayed) ? new Promise(resolve => {resolvePoll=resolve;}) :
      Promise.resolve({vlc_active:true, title:"Example"}));
    const oldPoll=poll();
    await Promise.resolve();
    reset({quality:"2160p"});
    resolvePoll({quality:{width:1920},video_resolution:"1920x1080",video_codec:"h264"});
    await oldPoll;
    eq([S.now.q,S.now.vres,S.now.vcodec], [null,null,null],
      "old VLC "+delayed+" response cannot overwrite a new source");
  }
}


// Handoff offers use the real reported playhead, not a guessed credits marker.
const nearEnd = new Function(extract("nearPlaybackEnd")+";return nearPlaybackEnd;")();
eq(nearEnd(3480,3600),true,"offer during the last two minutes");
eq(nearEnd(3400,3600),false,"do not cover the main episode");
eq(nearEnd(0,0),false,"unknown duration cannot trigger an offer");
eq(nearEnd(100,120),false,"short clips do not trigger episode offers");
// The "Playback ended" offer after VLC closes follows the server's watched rule.
const watched = new Function(extract("countsAsWatched")+";return countsAsWatched;")();
eq(watched(15,2706),false,"a VLC closed fifteen seconds in was a quit, not an ending");
eq(watched(2600,2706),true,"closed during the credits counts as watched");
eq(watched(2350,2706),false,"six minutes left is not the end");
eq(watched(2598,2706),true,"96% counts as watched");
eq(watched(0,0),false,"unknown duration offers nothing");
const shortcut = new Function(extract("handoffShortcut")+";return handoffShortcut;")();
const key={ctrlKey:true,altKey:true,code:"KeyN"};
eq(shortcut(key),"next","next key supports VLC's native binding");
eq(shortcut({...key,code:"KeyH"}),"home","home shortcut is distinct");
eq(shortcut({...key,repeat:true}),"","held keys cannot skip multiple episodes");
eq(shortcut({...key,target:{closest:()=>true}}),"","editing text never triggers playback");

eq(shortcut({code:"KeyN"},true),"next","plain N works in the end panel");
eq(shortcut({code:"KeyH"},true),"home","plain H works in the end panel");
eq(shortcut({code:"KeyN"}),"","plain keys do nothing outside the end panel");
eq(shortcut({code:"KeyH",target:{isContentEditable:true}},true),"","editable content keeps single keys");
eq(shortcut({code:"KeyN",isComposing:true},true),"","IME composition cannot start playback");
eq(shortcut({code:"KeyN",altKey:true},true),"","Alt alone is not a handoff shortcut");
{
  const S={now:{data:{},posAbs:3500,dur:3600}},handoff={};
  const enabled=new Function("S","handoff",extract("nearPlaybackEnd")+extract("activeEndWindow")+extract("plainHandoffKeys")+";return plainHandoffKeys;")(S,handoff);
  eq(enabled(),true,"near-end plain keys enabled");
  S.now.data=null;
  eq(enabled(),false,"closed player with stale end position cannot reopen the offer or bind keys");
  S.now.data={};
  S.now.posAbs=10;
  eq(enabled(),false,"seeking earlier disables plain keys");
  handoff.ended=true;
  eq(enabled(),true,"plain keys remain available after playback ends");
  handoff.dismissed=true;
  eq(enabled(),false,"dismissing the offer disables plain keys");
  handoff.dismissed=false;S.now.warming=true;
  eq(enabled(),false,"starting media disables plain keys");
}

// Starting the next item must wait for the bridge's gone acknowledgement.
for(const scenario of ["gone","timeout","error"]){
  const calls=[], S={now:{vlc:true,vlcTitle:"Example S01E01",data:{},playing:true}};
  const handoff={};
  const stop = new Function("S","handoff","api","$","setTimeout","stopVlcPoll","startVlcPoll","renderHandoff",
    extractFrom("async function stopPlayback")+";return stopPlayback;")(
    S,handoff,async path=>{calls.push(path); if(scenario==="error") return {error:"offline"};
      return path.startsWith("/api/position")?{gone:scenario==="gone"}:{ok:true};},
    ()=>({classList:{remove(){}}}),resolve=>resolve(),()=>{},()=>{},()=>{});
  const ok=await stop({stay:true});
  eq(ok,scenario==="gone","stop succeeds only after acknowledgement: "+scenario);
  eq(!!S.now.data,scenario!=="gone","failed stop preserves current playback controls: "+scenario);
  eq(S.now.stopping,false,"stop lock released: "+scenario);
  if(scenario==="gone") eq(calls.some(p=>p==="/vlc/control"),false,"already closed VLC needs no queued stop");
}
{
  const calls=[], handoff={data:{next:{query:"Example S01E02"}}}, S={now:{data:{}}};
  let acknowledge;
  const advance=new Function("handoff","S","prepareHandoff","renderHandoff","stopPlayback","resetHandoff","fastPlay",
    extractFrom("async function advancePlayback")+";return advancePlayback;")(
    handoff,S,async()=>{},()=>{},()=>new Promise(r=>{acknowledge=r;}),()=>{},async()=>calls.push("play"));
  const pending=advance(handoff.data.next);
  eq(calls.length,0,"next does not launch while the old VLC is closing");
  await advance(handoff.data.next);
  eq(calls.length,0,"double-click cannot launch a second handoff");
  acknowledge(true); await pending;
  eq(calls,["play"],"one next launch after confirmed stop");
}

const midnight=Date.parse("2026-10-20T22:43:00Z");
eq(api.episodeUnaired({air_date:"2026-10-21",unaired:false},midnight),false,"server release verdict wins over UTC date");
eq(api.episodeUnaired({air_date:"2026-10-21",unaired:true},midnight),true,"same-day future timestamp remains unaired");
eq(api.episodeUnaired({air_date:"2026-10-21"},midnight),false,"old-server fallback uses Stockholm date");
eq(api.episodeWaitNote({searching:{air_date:"2026-10-21",unaired:true},results:[]},midnight),"Not released yet · airs 2026-10-21","quick play explains upcoming release without retry");
eq(api.episodeWaitNote({searching:{unaired:false},results:[]},midnight),"No sources available yet for this episode. Check again later.","released episode without sources is not a playback failure");
eq(api.episodeWaitNote({searching:{unaired:false},results:[{id:1}]},midnight),null,"available episode can play");
const endedOfferExpired=new Function(extract("endedOfferExpired")+"; return endedOfferExpired;")();
const ended={ended:true,endedAt:1000,busy:false,error:""};
eq(endedOfferExpired(ended,300999),false,"end offer allows five minutes to choose");
eq(endedOfferExpired(ended,301000),true,"end offer expires at five minutes");
eq(endedOfferExpired(ended,7201000),true,"returning to a suspended tab expires an hours-old offer");
eq(endedOfferExpired({...ended,busy:true},7201000),false,"expiry never interrupts a handoff");
eq(endedOfferExpired({...ended,error:"stop failed"},7201000),false,"actionable failure remains visible");
eq(endedOfferExpired({...ended,ended:false},7201000),false,"credits offer is not aged out before playback ends");
const taste=new Function(["tasteSortValue","compareTasteItems","applyTasteBoost"].map(extract).join("\n")+";return {compareTasteItems,applyTasteBoost};")();
const picks=[{title:"Strong",media_type:"tv",rank:1,rt_score:94},{title:"Other",media_type:"tv",rank:10,rt_score:96}];
const ranked=picks.map(p=>taste.applyTasteBoost({...p},picks,true)).sort(taste.compareTasteItems);
eq(ranked.map(p=>p.title),["Strong","Other"],"small RT gap can yield to curated taste preference");
eq([{title:"Higher",rt:100,tasteBoost:0},{title:"Lower",rt:90,tasteBoost:5}].sort(taste.compareTasteItems)[0].title,"Higher","RT remains dominant across a substantial score gap");
eq([{title:"Unknown",rt:null,tasteBoost:5},{title:"Known",rt:20}].sort(taste.compareTasteItems)[0].title,"Known","missing RT is not fabricated from taste rank");
eq(taste.applyTasteBoost({title:"Strong"},picks,true).tasteBoost,5,"watchlist overlap inherits the same taste signal");
eq(taste.applyTasteBoost({title:"Strong"},picks,false).tasteBoost,0,"same-named movie does not inherit a series preference");
{
  // 2026-11-22: the To-Watch list flashed through a new order on every score that
  // arrived. It must re-sort once, after the last lookup, and never under a user who
  // has scrolled or focused a row.
  const build=(o)=>{
    const sorted=[],timers=[];
    const settle=new Function("toWatchMetaActive","toWatchMetaQueue","document","sortTasteRows","setTimeout","TASTE_SETTLE_MS","TASTE_SETTLE_MAX_MS",
      ["tasteLookupsPending","userHasScrolled","settleTasteBox"].map(extract).join("\n")+";return settleTasteBox;")(
      o.active||0,o.queue||[],{scrollingElement:{scrollTop:o.scrollTop||0},activeElement:null},
      b=>sorted.push(b),(fn,ms)=>timers.push(ms),250,5000);
    const box={__tasteSince:Date.now()-(o.waited||0),__tasteDone:!!o.done,contains:()=>!!o.focused};
    settle(box); return {box,sorted,timers};
  };
  // Live scores are remembered so the next visit paints in its final order.
  const store={};
  const ls={getItem:k=>store[k]??null,setItem:(k,v)=>{store[k]=v;}};
  const rt=new Function("localStorage","setTimeout","clearTimeout",
    "const RT_CACHE_KEY='spela.liveScores.v1';let _rtCache=null,_rtSaveTimer=0;"+
    ["rtCacheMap","withCachedRt","rememberRt"].map(extract).join("\n")+";return {withCachedRt,rememberRt};")(ls,fn=>{fn();return 1;},()=>{});
  const stale={title:"Booksmart",rt:70};
  eq(rt.withCachedRt({...stale}).rt,70,"no remembered score leaves the saved one");
  rt.rememberRt({title:"Booksmart"},91);
  eq(rt.withCachedRt({...stale}).rt,91,"a remembered live score replaces the saved one before sorting");
  eq(JSON.parse(store["spela.liveScores.v1"]),{booksmart:91},"scores persist by lower-cased title");
  eq(rt.withCachedRt({title:"BOOKSMART"}).rt,91,"title case does not matter");
  let r=build({}); eq([r.sorted.length,r.box.__tasteDone],[1,true],"idle list re-sorts once");
  r=build({active:2}); eq([r.sorted.length,r.timers.length,r.box.__tasteDone],[0,1,false],"lookups still arriving: wait, do not sort");
  r=build({queue:[1],waited:6000}); eq([r.sorted.length,r.box.__tasteDone],[1,true],"a lookup that never returns cannot hold the sort forever");
  r=build({scrollTop:400}); eq([r.sorted.length,r.box.__tasteDone],[0,true],"a scrolled list is never re-sorted under the user");
  r=build({focused:true}); eq([r.sorted.length,r.box.__tasteDone],[0,true],"a focused row is never moved");
  r=build({done:true}); eq([r.sorted.length,r.timers.length],[0,0],"a list already settled stays put");
}
{
  const pending=[],calls=[];
  const loader=new Function("api","titleMetaQS",`const toWatchMetaCache=new Map(),toWatchMetaQueue=[];let toWatchMetaActive=0;${extract("pumpToWatchMeta")} ${extract("loadToWatchMeta")} return loadToWatchMeta;`)(
    key=>{calls.push(key);return new Promise(resolve=>pending.push(resolve));},x=>x.title);
  const first=loader({title:"0"},true);
  eq(loader({title:"0"},true)===first,true,"overlapping rows share a metadata request");
  const jobs=[first,...Array.from({length:6},(_,i)=>loader({title:String(i+1)},true))];
  eq(calls.length,4,"prefetch starts at most four metadata requests");
  pending.splice(0).forEach(resolve=>resolve({rt:95}));
  await new Promise(resolve=>setTimeout(resolve,0));
  eq(calls.length,7,"queued rows load without waiting to scroll");
  pending.splice(0).forEach(resolve=>resolve({rt:95})); await Promise.all(jobs);
  // A row the server already sent with its card asks for nothing.
  const before=calls.length;
  const card={rt:91,poster_url:"p"};
  eq(await loader({title:"Booksmart",meta:card},false),card,"a row with its card attached uses it");
  eq(calls.length,before,"a row with its card attached makes no request");
}
{
  const shown=new Function(`${extract("freshShown")} return freshShown;`)();
  const f=n=>({media_type:"movie",title:"f"+n}), s=n=>({media_type:"tv",title:"s"+n});
  const names=items=>shown(items).map(x=>x.title).join(" ");
  eq(names([s(1),f(1),f(2),f(3),s(2),s(3)]),"f1 f2 s1 s2","fresh picks: two films, then two series");
  eq(names([f(1),f(2),f(3),f(4),f(5),s(1)]),"f1 f2 f3 s1","fresh picks: films fill in for missing series");
  eq(names([f(1),s(1),s(2),s(3),s(4)]),"f1 s1 s2 s3","fresh picks: series fill in for missing films");
  eq(names([f(1)]),"f1","fresh picks: a short list shows what there is");
  const line=new Function("fmtDate",`${extract("freshMetaLine")} return freshMetaLine;`)(d=>d?"Nov 24":"");
  eq(line({media_type:"movie",rt:97,date:"2026-11-24"}),"Movie · 🍅 97 · streaming Nov 24","fresh picks: a film says when it reached streaming");
  eq(line({media_type:"tv",rt:99,date:""}),"New series · 🍅 99","fresh picks: no date, no trailing words");
}
console.log(failed === 0 ? "ALL PASS" : `${failed} FAILED`);
process.exit(failed === 0 ? 0 : 1);
