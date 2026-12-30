# spela

**Search. Play. Done.** One binary between "I want to watch this" and it playing.

```bash
spela search "28 Years Later"     # finds it, ranks the sources
spela play 1                      # plays it
```

Or open `http://<host>:7890/remote` on a phone or laptop and tap. The web remote is the
main way spela is used now; the CLI and the HTTP API do the same things.

spela searches for torrents, streams them through an embedded BitTorrent client
(librqbit), transcodes what needs transcoding with ffmpeg, finds and syncs subtitles, and
plays to whatever screen you point it at: a Chromecast, VLC on a desktop, a browser tab,
or a local renderer on a small Linux box. It also keeps track of what you have watched
and what is worth watching next.

No media library to maintain. No fifteen-app Docker stack. No Node subprocess.

![The home queue: what you are part-way through, what is new in shows you follow, and what airs next](docs/screenshots/home-queue.png)

## Optional: stop sharing finished downloads

`stop_upload_when_done = true` pauses a torrent within a minute of it finishing. The default shares it until it has been watched. Pieces are still uploaded while it downloads.

## Optional: a TV as play target, and what you stream on an Apple TV

Both are off until set in `config.toml`.

```toml
# Put library films and search results on a DLNA TV (built against Samsung). No app on the TV.
dlna_tv = "http://192.168.1.60:9197/dmr"
dlna_tv_name = "Living room TV"

# Keep a "Streaming" list of what is watched in other apps on an Apple TV.
appletv_helper = ["python3", "/path/to/spela/helpers/appletv.py"]
```

- The TV fetches the file from `stream_host`, so that address must be reachable from it. The file is sent as it is, without transcoding: a format the TV cannot decode will not play.
- The TV plays the first sound track. When that is not the wanted language and the file has it, spela first writes a copy with only that track (about a minute for a film on disk).
- The subtitle is the `.srt` beside the film, else an English one is fetched.
- The Apple TV helper needs [pyatv](https://pyatv.dev) and one pairing (`atvremote wizard`). A programme is listed after five minutes of playing; the list is `streaming.json` in spela's state folder, and tapping an entry opens that app on the Apple TV.

## Why?

Because "I want to watch a movie" shouldn't require Sonarr + Radarr + Prowlarr +
qBittorrent + Jellyfin + a NAS + a weekend of configuration. And because your voice
assistant should be able to play something when you ask nicely.

## What it does

**Playing things**

- **Search by name, play by number.** TMDB works out whether you mean a film or a series;
  `S03E07` in the query is understood.
- **Four kinds of screen.** Chromecast (transcoded to H.264 via NVENC), VLC on a desktop
  (native decode, the default there), a browser tab (HEVC passed through untouched where
  the browser can decode it), and a local renderer on a small Linux box. The remote
  defaults to whichever suits the device you opened it on.
- **A quality control, because the guards are judgement.** `Auto · 4K · 1080p · Saver`.
  Auto is the ranker's own opinion; the others exist because it is judgement rather than
  fact, and both directions of being wrong are ones only you can see. Auto stops rewarding
  size once the picture is good enough, so it picks a well-seeded streaming-grade copy over
  a disc remux three times its size; 4K asks for the fattest 4K outright. Saver caps at
  1080p **and** takes the smallest encode, which is roughly 12 GB against 1 GB for the
  same episode; it is the default off-LAN, where bandwidth is likely to cost money.
- **Away from home it measures the link.** A computer times one download and gets what the link
  carries; a phone, or a computer whose link is slow, gets the small file.
- **Subtitles that are actually in sync.** An embedded track in your language is used
  first, because it is synced by construction. Otherwise OpenSubtitles, aligned to the
  release with [alass](https://github.com/kaegi/alass) against the densest embedded
  track, and cached per episode so the second open is instant rather than forty seconds.
- **Never a dub.** The audio track is chosen by the title's original language, so a
  Danish film plays Danish and a Korean one Korean, even when the release labels the dub
  as default. A release that is itself a dub is marked, ranked below every real source
  and never played by itself.
- **Local files first.** If a complete, healthy copy is already on disk, and the ranking would
  class it no worse than the release it chose (not a dub, a cam copy or Dolby Vision
  profile 5 where the choice was none of those), it is served straight from there,
  fully seekable, with no torrent involved — including files a separate library daemon
  serves from an external drive, and a season pack opens an episode chooser rather than
  guessing. Incomplete owned files use piece-aware streaming to fill missing gaps;
  [download percentage alone does not establish readiness](docs/PLAYBACK_READINESS.md).
- **Repeat plays start instantly.** A completed Chromecast transcode is kept in a
  size-capped cache, so watching the same thing again skips the transcode entirely.
- **Choose what plays next.** Near the end, the remote offers the next aired episode
  and recent followed series. Next episode and Stop & home are also in the player HUD;
  Ctrl+Alt+N / Ctrl+Alt+H work in the remote and, with the
  [Hammerspoon integration](integrations/hammerspoon/README.md), while VLC has focus.
  Near the end of playback in VLC you can also simply press **N** or **H**.
  Episode metadata loads ahead; torrent downloads start when you choose to play.

**Keeping track**

- **A queue that knows where you are.** Continue watching, new episodes of shows you
  follow, what airs next and when, and recommendations.
- **Suggestions and saved titles stay separate.** To Watch keeps curated recommendations
  alongside the saved Series/Movies shelves, ordered mainly by RT with a small taste
  adjustment. Artwork loads ahead through a bounded queue.
  [How curation, sorting and loading differ](docs/watch_tracker_roadmap.md#to-watch-presentation).
- **A watch ledger** as the single record of both progress and what you have seen, with
  loved / not-for-me ratings and a Rewatch shelf that reads it from the other side.
- **Schedules plus source availability.** TVmaze supplies verified episode dates, with
  TMDB as fallback; neither a date nor a synthetic streaming timestamp proves availability.
  Release-day source checks run without an open browser and never start downloads.
  [Cadence, evidence and limits](docs/EPISODE_AVAILABILITY.md).
- **Enough to decide with**: a Rotten Tomatoes score, a click-to-load trailer, and for a
  series a status badge (returning, undecided, ended, cancelled) merged from two sources
  that disagree usefully — one of them has a word for "aired but undecided" and the other
  distinguishes cancelled from finished.
- **A dated intel note** under that badge, written by an assistant through `POST
  /show-notes` rather than fetched: reception, renewal talk, and why a thing was
  cancelled. It is pull rather than push, so a note is only as current as its last
  refresh, and the interface says so once it goes stale.

![The to-watch list: recommendations with a one-line reason each, then the series shelf with scores and years](docs/screenshots/to-watch.png)

**Behaving itself**

- **Bounded disk.** A 100 GB cache cap with least-recently-used eviction, plus a
  host free-space floor, enforced on every path that can start a download.
- **Bounded upload.** Seeding is capped at 100 Mbit/s, and a finished download stops
  sharing once you have watched it. Sharing back is the default; sharing forever, for
  things nobody will watch, is not.
- **Downloads are remembered** across a restart, along with which pieces are already
  good, so resuming a source is a lookup rather than a swarm round-trip and a full
  re-read of the file.
- **It gives up on dead sources instead of spinning.** A source delivering nothing after
  a grace period is raced against alternatives of the same or better picture quality, and
  the remote rotates past dead ones out loud rather than silently.
- **Thin swarms get help**: twenty public trackers injected session-wide, an inbound peer
  listener so other peers can reach you, the head and tail of a file fetched first so a
  player's container probe does not block, and a blocklist that bans the decoy ranges
  which fill connection slots without ever sending bytes.
- **Redeploys do not drop the port.** The listening sockets are held by systemd across a
  restart, so a browser or VLC reconnects rather than failing.

![The search card: a quality control beside the Movies/TV toggle, a status badge, a Rotten Tomatoes score, and a trailer that loads only when clicked](docs/screenshots/search-card.png)

## How sources are ranked

Lower is better, and each tier is a value computed per result — never a pairwise
threshold, which is how you get an ordering that changes depending on the input order, or
a sort that panics. The ranker is a sort key with a derived order rather than a comparison
function, so a rule that looks at the other candidate cannot be written.

0. **The right film, before anything.** Films share titles, and the tracker sometimes
   lists one under the other's id. A release naming a year more than one away from the
   film's is the other film: it sinks to the bottom, marked, and never plays by itself.
   Years that are part of the title do not count (`Blade.Runner.2049.2017`). A film
   that has not been released yet is not searched at all, like an unaired episode.
1. **A release spela can address first.** The tracker names which file inside a torrent
   is the video; when it cannot, spela has to fetch every file — fine for a single-file
   release, ruinous for a Blu-ray disc folder where the feature is one file among dozens
   of menus and extras. Those sink to the bottom of the list, marked, rather than
   disappearing from it.
2. **Non-Dolby-Vision first**, and this one is a hard gate for the Chromecast: consumer
   NVENC cannot parse a DV profile 5/7 RPU, so those releases produce no output at all.
   For native decoding (VLC) the gate holds for profile 5 alone, Dolby Vision with no
   ordinary HDR picture underneath, which VLC shows green; it is read from the release
   name. Hybrid releases (`DV HDR`, profile 8) are only a preference. Plain HDR10 is
   unaffected.
3. **A real source before a cam copy.** A release filmed in a cinema still says 1080p
   and still has a size, so everything below would rank it as picture. It is read from
   the release name after the year, not from the tracker's quality label, which calls
   every release of a film titled *Cam* a cam. It sinks and is marked rather than
   removed, and it never plays by itself: when cams are all there is, the remote says
   there is no release yet, and the fallback and the race step over them. A cam plays
   only from a deliberate tap on its marked row.
4. **The original audio before a dub.** A release is a dub when it is tagged for another
   language and the title's own language is named nowhere: not in the file name, not in
   the torrent's title, not on the tracker's own language line. Subtitle tags are read
   apart from audio tags, so the original with French subtitles is not a dub, and a
   release that says it carries two audio tracks is not one either. A dub sinks below
   every real source whatever its resolution, is marked with its language, and plays
   only from a deliberate tap, like a cam.
5. **Resolution, scoped to the target.** A Chromecast is a 1080p screen fed by a
   transcoder, so `1080p > 720p > 480p > 2160p`. A 4K monitor decoding natively is the
   other way round, `2160p > 1080p > 720p > 480p`, because a 1080p source upscaled twice
   reads as soft at close distance whatever its bitrate. The one thing that can still
   push a 4K down is bits-per-pixel: a 2160p carrying under half a good 1080p's data
   per pixel will look worse than the 1080p it would displace. "A good 1080p" is capped:
   measured against the fattest 1080p in the list, a 40 GB remux made every 4K that was
   not itself a remux look starved. That comparison is
   weighted by codec, since HEVC gets substantially more picture out of the same byte
   than H.264 does, and ignoring that refused legitimate 4K releases by a hair.
6. **Language fit** against the show's original language: a clean release, then a
   multi-market one, then the original packaged with another market's subtitles.
7. **H.264 over HEVC**, but only for targets that re-encode through NVENC, where H.264
   plays instantly, and not when the best-seeded HEVC has thirty times its seeds. Skipped
   entirely for native decoding.
8. **Bitrate, via file size, up to "good enough".** Every candidate in one search is the
   same minutes, so size *is* bitrate, in logarithmic bands. That holds only while the
   size is one file, which is what the first tier is there to guarantee. With the runtime
   from TMDB the size becomes megabits per second, and each resolution has a level past
   which more bytes earn nothing: about 18 Mbps of HEVC at 2160p, about 9 of H.264 at
   1080p. Among the releases at or above it, the lean ones come first: those no more
   than twice the size of the smallest that is enough. Seeds decide within the lean ones,
   then within the rest. A disc remux at 65 Mbps costs three times the download, the wait
   and the cache of a 20 Mbps streaming copy for a difference few screens show, so it
   stays in the list without leading it, however well seeded it is.
   In Auto and 1080p modes, similar-sized sources share size priority: within each
   quality/language/codec-preference group, largest-first bands span at most 10%.
   Each band takes its best size score, so a missing codec tag or a small difference
   across a size threshold cannot alone defeat a healthier swarm. This is a ranking
   tolerance, not a claim that the files have the same codec or picture quality.
9. **More seeds**, as the final tiebreak.

**Seeds prefer; they do not exclude.** A viability bar used to demote thin swarms
outright, which is a prediction about delivery in a system that measures delivery: a
slow pick gets up to two equals started beside it, a stall gate condemns a source sending
nothing, and the fallback walks down the ranked list out loud — all of which observe what
actually arrives instead of guessing from a tracker's count. An equal has the same
resolution and about the same size, and the play moves to it only when it can be opened
first, so a faster start never quietly costs picture quality.
**Being one episode inside a season pack costs nothing** either: the tracker names the
episode file, spela fetches only that one, and a pack is not a larger download. That is
the same naming the first tier depends on — where it is missing, there is no single file
to fetch.

![The library view: everything already on disk, as a poster grid](docs/screenshots/library.png)

## Architecture

```
Web remote (/remote) · CLI · HTTP API · voice assistant
        ↓
spela server (axum, on your LAN)
        ↓
TMDB + TVmaze (metadata) → Torrentio (sources) → librqbit (embedded BitTorrent)
        ↓
a complete local file, if there is one — otherwise a Range-capable stream off the torrent
        ↓
ffmpeg, only where it is needed:
   Chromecast  → H.264 + AAC via NVENC, HLS with MPEG-TS segments, subtitles burned in
   browser     → HEVC copied into fMP4, full resolution and bitrate, no re-encode
   VLC / local → no transcode at all; the player decodes natively
```

The CLI is a thin HTTP client and the server does everything, so both can live on one
machine or be split across a LAN.

## Install

### Prerequisites

- **Rust** (the BitTorrent client is embedded — no Node dependency)
- **ffmpeg** (NVENC if you have it; CPU fallback works, just slower to start)
- A **TMDB API key** (free at [themoviedb.org](https://www.themoviedb.org/settings/api))
- Optionally **alass** for subtitle alignment, and a Chromecast or VLC

### Build and set up

```bash
git clone https://github.com/semikolon/spela.git
cd spela
cargo build --release
./target/release/spela setup     # discovers devices, writes ~/.config/spela/config.toml
spela server
```

Then open `http://<host>:7890/remote`.

spela has no login. It answers only the home network and VPNs (loopback, private and
Tailscale address ranges) and returns 403 to everyone else. A reverse proxy in front of
it must set `X-Forwarded-For`, because that is how the client behind the proxy is judged.

## Usage

```bash
# Search — the media kind is explicit when you know it, guessed when you don't
spela search "Severance"
spela search "Legion" --season 1 --episode 5

# Play (result number from the last search)
spela play 1
spela play 1 --cast "Bedroom TV"
spela play 1 --no-subs
spela play 1 --seek 600            # start ten minutes in, re-transcoding from there

# Controls
spela pause / resume / stop
spela volume 80
spela seek 300                     # absolute position in the episode, not in the stream
spela seek                         # resume where you left off

# Navigation and info
spela next / prev
spela status / targets / history / config
spela config default_device "My TV"
```

## Configuration

`~/.config/spela/config.toml`:

```toml
server = "media.local:7890"
default_device = "Living Room TV"
subtitles = "en"
tmdb_api_key = "your-key-here"
mdblist_api_key = "optional-key"   # Rotten Tomatoes scores; omit and they are simply absent
hls_cache_cap_mb = 12288           # completed Chromecast transcodes, least-recently-used
stream_host = "media.local"      # what a Chromecast can fetch from; never localhost
media_dir = "~/media"
port = 7890

# Optional: fallbacks for when mDNS discovery fails
[known_devices]
"Living Room TV" = "192.168.1.50"
```

Only `spela setup` writes this file; everything else in it is yours to edit.

## Worker safety

ffmpeg transcode workers and the torrent session are owned resources, not disposable
background noise, and worker cleanup must stay separate from media cleanup.
`spela kill-workers` terminates spela's own ffmpeg workers without touching media files or
playback history. See [OPERATIONS.md](OPERATIONS.md) for the emergency checklist and the
systemd resource limits to install on a production host.

A download is marked complete only when the file's physical bytes match the expected
size. Never infer completeness from playback duration — that makes partial files eligible
to be served as whole ones.

## Known limitations

- **Seeking past the transcode frontier** restarts the transcode from that point rather
  than jumping instantly. Within what has already been transcoded, seeking is immediate.
- **Chromecasts hardcode Google DNS** and ignore the DHCP-advertised resolver, so a
  hostname in `stream_host` cannot be resolved by the receiver and the load fails
  silently. Use a LAN IP, or a router-side redirect of the device's port-53 traffic.
- **Subtitles are dropped on the browser HEVC path**, because burning them in would mean
  re-encoding the thing that path exists to avoid.
- **Old Chromecast firmware (CrKey 1.56)** constrains the HLS output: v3/v4 manifests
  only, MPEG-TS segments rather than fMP4, and a synthetic master playlist carrying
  explicit codec, bandwidth and resolution hints.
- **The intro clip** forces a full re-encode of both the clip and the stream, adding
  about thirty seconds to startup.

## API

The CLI and the remote are both clients of the same HTTP API. Grouped, not exhaustive:

| Group | Endpoints |
|---|---|
| Playback | `/search` `/play` `/stop` `/pause` `/resume` `/seek` `/seek-retranscode` `/volume` `/next` `/prev` `/status` `/progress` `/position` |
| Web remote | `/remote` `/home` `/recent` `/title-meta` `/poster/{size}/{file}` |
| VLC | `/vlc/{id}/ready` `/vlc/{id}/open.m3u` `/vlc/{id}/stream` `/vlc/{id}/sub.srt` `/vlc/control` `/vlc/pending` `/vlc/gone` `/vlc/enqueue-next` |
| Streaming | `/hls/master.m3u8` `/hls/playlist.m3u8` `/hls/{segment}` `/hls/init.mp4` `/hls_cache/{key}/{file}` `/stream/transcode` `/torrent/{id}/stream/{file_idx}` (loopback only) |
| Library | `/library` `/library/files` `/library/vlc.m3u` |
| Watch tracking | `/watched` `/watched-add` `/watched-remove` `/watched-rate` `/watched-backfill-ids` `/following` `/following/add` `/following/mark` `/following/remove` `/following/seen-seasons` `/continue/remove` `/pending-watched` `/pending-watched/resolve` |
| Queue and picks | `/watchlist` `/recommendations` `/show-notes` `/queue` `/up-next` `/show-progress` |
| Chromecast | `/targets` `/cast-info` `/api/cast-config` `/api/position` `/api/position/reset` `/api/retry` `/api/seek-restart` `/cast-receiver.html` |
| Other | `/history` `/config` |

## Tests

```bash
bin/test-all.sh
```

It runs the unit tests and whole plays: the real server, a swarm on this machine, a player that
asks for what the page and VLC ask for, and the page itself in a browser without a window
(`tests/plays/`). A deploy with `bin/deploy-server.sh` runs it first.

## License

MIT
