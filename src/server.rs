use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use anyhow::Context;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::{Any, CorsLayer};

use crate::cast::{self, CastController};
use crate::config::Config;
use crate::disk;
use crate::fresh;
use crate::pick;
use crate::search::{SearchEngine, SearchResult};
use crate::state::{AppState, CurrentStream, InProgressEntry, HWM_CLEAR_FRACTION};
use crate::subtitles;
use crate::torrent;
use crate::torrent_engine::{self, TorrentEngine};
use crate::torrent_stream;
use crate::transcode;

pub struct ServerState {
    /// The file and subtitle the DLNA TV is being given (`/tv/film`, `/tv/subs.srt`).
    pub tv_file: Mutex<Option<(PathBuf, Option<Vec<u8>>)>>,
    /// Which TV play is being followed; a newer one ends the older follower.
    pub tv_play_number: std::sync::atomic::AtomicU64,
    /// Clients that have said their connection costs money (`/link`), and when.
    pub metered: Mutex<std::collections::HashMap<std::net::IpAddr, Instant>>,
    pub streaming: Mutex<crate::streaming::Tracker>,
    pub config: Config,
    pub search_engine: SearchEngine,
    pub cast: Mutex<CastController>,
    pub state_dir: PathBuf,
    pub media_dir: PathBuf,
    /// PID of the running ffmpeg transcode process (if any)
    pub ffmpeg_pid: Mutex<Option<u32>>,
    /// One startup/stop owns the shared transcoder and scratch directory at a time.
    playback: PlaybackControl,
    /// librqbit-backed pure-Rust torrent engine (since v3.3.0 / Apr 30, 2026
    /// — Phase 3 dropped the optional webtorrent fallback after the Phase 2
    /// live test validated peer attach + end-to-end cast on librqbit). The
    /// engine is in-process; torrent streams are served on the same axum
    /// router as `/hls/master.m3u8`, no separate :8888 HTTP server.
    pub torrent_engine: Arc<TorrentEngine>,
    /// Apr 30, 2026 (security audit H2): precomputed Host-header allowlist
    /// for the require_host_header middleware. Built once at startup from
    /// `Config` via `compute_host_allowlist`. Loopback + stream_host +
    /// config.allowed_hosts; no hostname is built in.
    pub host_allowlist: std::collections::HashSet<String>,
    /// 2026-07-04: live warmup progress. While `do_play` blocks setting up a
    /// stream (torrent connect → download → transcode pre-buffer → cast LOAD),
    /// this holds enough state for a concurrent `GET /progress` request to
    /// report second-by-second progress to the web remote's loading screen.
    /// Published via `begin_warmup` (RAII) and cleared automatically when the
    /// returned guard drops on ANY do_play return path (success OR the many
    /// early error-returns) — so `/progress` can never report a stale warmup.
    pub warmup: Mutex<Option<Warmup>>,
    /// When each VLC-path torrent was first polled for readiness, so a stalled source can
    /// be given up on. The Chromecast path gets this from `check_torrent_progress`, which
    /// blocks; the readiness endpoint is polled every ~1.5s and cannot block, so it
    /// measures elapsed time across polls instead.
    /// Media duration per torrent, probed ONCE from the partial file. Runway is only
    /// meaningful in seconds-of-video, which needs a duration, and while a stream is still
    /// buffering nothing is playing yet so `live_position` has none.
    pub media_dur: Mutex<HashMap<u32, f64>>,
    /// Per torrent: when readiness polling began after hashing, and the bytes it had then.
    pub vlc_first_poll: Mutex<HashMap<u32, (Instant, u64)>>,
    pub vlc_buffer_progress: Mutex<HashMap<(u32, u32), BufferProgress>>,
    /// A VLC play in flight owns a COPY of the result list it was chosen from,
    /// keyed by the chosen release's infohash.
    ///
    /// `last_search` is ONE mutable slot, and result ids are positions in it, so
    /// every `/vlc/{id}/…` request resolves through whatever the newest search
    /// left there. That is survivable for a request that completes in
    /// milliseconds and ruinous for the readiness poll, which runs for as long
    /// as the torrent takes — an hour, on a thin 4K swarm. Observed 2026-09-20:
    /// a wait on a 4K film was still polling when a tap on the To-Watch list
    /// searched a different title; the poll's id then named a release of THAT
    /// show, the server started it, it became ready in minutes because a TV
    /// episode is small, and VLC opened the wrong thing entirely.
    ///
    /// Pinning the whole search rather than the single row is deliberate: the
    /// readiness path reads the show's title, original language and imdb id for
    /// the audio-language preference, the bypass match and the subtitle key, so
    /// a lone row would leave those resolving against the new search.
    pub vlc_intents: Mutex<HashMap<String, (Instant, u64, crate::search::SearchResult)>>,
    /// Result ids whose source race has already been run, so a ~1.5s poll cannot start a
    /// fresh race on every tick.
    pub vlc_raced: Mutex<HashMap<String, Instant>>,
    /// The release running beside a slow pick, by the pick's magnet.
    pub vlc_rivals: Mutex<HashMap<String, Rivals>>,
    /// Titles whose likely plays were looked up ahead of a search, and when (`prepare_play`).
    pub prepared: Mutex<HashMap<String, Instant>>,
    /// In-flight torrent starts, keyed by magnet. See `begin_or_poll_start`.
    pub starts: Mutex<HashMap<String, StartRecord>>,
    /// 2026-09-05: episode keys with no English subtitle anywhere, and when that was
    /// established. VLC re-requests a failing `--input-slave` about four times before
    /// giving up (measured), and a cold miss can cost tens of seconds, so without this
    /// a subtitle-less title would stall the open once per retry. Expires
    /// (`SUB_MISSING_TTL`) because OpenSubtitles gains files for a fresh episode over
    /// the following days.
    pub sub_missing: Mutex<HashMap<String, Instant>>,
    /// 2026-09-06: ffprobe results per file path, for the quality label. The
    /// answer never changes for a given file, and probing costs 100-300 ms, so
    /// it is read once and kept. Keyed by path rather than by result id because
    /// the file is the thing being described — Local Bypass can serve a
    /// different release than the one ranked, and the label must follow the
    /// bytes rather than the intent.
    pub media_probe: Mutex<HashMap<String, crate::transcode::MediaQuality>>,
    /// Path of the file currently being served to VLC. The quality label follows
    /// the BYTES, and this is where the bytes are named — `/api/position` is
    /// addressed by title and has no result id to resolve from. Set when the
    /// stream is served, cleared by `/vlc/gone`.
    pub serving_path: Mutex<Option<String>>,
    /// 2026-09-05: subtitle cache keys already warmed (or warming) in the background.
    /// `/vlc/{id}/ready` is polled ~1.5s and the warm can take tens of seconds when
    /// alass aligns against a complete 5GB file, so without this guard every tick
    /// would spawn another identical fetch. Membership means "do not spawn again",
    /// never "the file is on disk" — the cache file's own existence is that answer.
    pub sub_warmed: Mutex<HashSet<String>>,
    /// One subtitle is fetched at a time: they all go through one shared file, and two at once
    /// read the same film twice.
    pub sub_fetch: tokio::sync::Mutex<()>,
    /// 2026-07-07: the web-remote scrubber's LIVE playback position, distinct
    /// from the resume HWM in state.json. The HWM (`get_position`) is
    /// max-only (`save_position_smart` refuses to move it backward), so it can
    /// NEVER reflect a backward seek — a scrubber reading it snaps back to the
    /// furthest-watched point on every poll (the 2026-07-06 Spider-Noir bug:
    /// dragging back from 26min kept jumping to 26min). This cell holds the
    /// actual current absolute position, updated by cast_health_monitor every
    /// poll (≤5s) AND immediately by `handle_seek`, so `/api/position` (which
    /// ONLY the scrubber consumes) returns truth. Resume semantics are
    /// untouched — auto-resume + no-arg seek call `get_position` directly.
    pub live_position: Mutex<Option<LivePosition>>,
    /// 2026-11-03: when an HLS segment (live or cached) was last served. The
    /// reaper reads it so a viewer still fetching is never cleaned up mid-play.
    pub last_segment_hit: Mutex<Option<std::time::Instant>>,
    /// 2026-07-28: last Open-in-VLC stream activity (Instant + title). The
    /// `/vlc/{id}/stream` path serves VLC directly and never registers a
    /// CurrentStream, so `/status` was blind to VLC playback. Each stream
    /// request stamps this; `/status` reports `vlc_active` when recent (<30s),
    /// so consumers (Ruby, the desk-dim daemon) can see VLC-on-this-Mac.
    pub vlc_activity: Mutex<Option<(Instant, String, Option<String>)>>,
    /// 2026-08-04: pending VLC control commands (pause/resume/seek/stop) for the
    /// Mac-side `spela-vlc-bridge` to drain + apply to the local VLC HTTP
    /// interface. spela runs on the server and CANNOT reach the Mac's loopback VLC,
    /// so the already-running watcher (which polls spela) is the relay: the web
    /// remote POSTs `/vlc/control` here, the watcher GETs `/vlc/pending` (drains)
    /// and issues the matching `?command=` to VLC. Each item = `{"cmd":..,"val":..}`.
    pub vlc_commands: Mutex<Vec<Value>>,
    /// 2026-08-04: torrent ids started for Open-in-VLC streams, so a NEW VLC play
    /// can stop the PREVIOUS one. Without this the per-play torrents accumulated
    /// (never torn down when VLC quits) until they exhausted the FD ceiling and new
    /// streams failed with EMFILE. Bounded to the current VLC stream.
    pub vlc_torrents: Mutex<Vec<u32>>,
    /// 2026-08-23: debounce timestamp for the per-torrent-start cap prune in
    /// `start_torrent_for_play`. The Open-in-VLC `/vlc/{id}/ready` endpoint is
    /// POLLED (~1 s) and calls `start_torrent_for_play` every tick, so without
    /// a debounce the prune (read_dir + du) would run every second. At most
    /// one prune per `PRUNE_DEBOUNCE_SECS` across all callers.
    pub last_prune: Mutex<Option<Instant>>,
}

/// Live playback position for the web-remote scrubber (see `live_position`).
#[derive(Clone)]
pub struct LivePosition {
    pub title: String,
    pub abs_secs: f64,
    /// Playback is not advancing even though VLC reports "playing". Carried so /status
    /// and /api/position describe the SCREEN rather than repeating VLC's label.
    pub stalled: bool,
    /// 2026-08-04: media duration (0 if unknown). Only the VLC scrubber reads
    /// this (via `/api/position`) — the Chromecast scrubber takes duration from
    /// `/status`'s `current.duration`. The VLC watcher's `/position` POST feeds it.
    pub dur: f64,
    /// VLC has QUIT (2026-09-05). Distinct from "no bytes lately": the bridge
    /// polls VLC's own HTTP interface, so a quit VLC is connection-refused,
    /// which is unambiguous. `vlc_active` could never carry this — it is
    /// byte-fetch freshness, and a VLC that buffers ahead goes quiet while
    /// still playing, which is exactly why the Now-view was left to be dismissed
    /// by hand. The remote reads this to tear the view down on its own.
    pub gone: bool,
    /// 2026-09-06: what the DECODER says it is playing — `"1920x872"`, `"hevc"` —
    /// read from VLC's own status by the bridge.
    ///
    /// Deliberately NOT taken from the release name. A filename is a CLAIM, and
    /// this project has two live proofs that the claim lies: a release titled
    /// `...H.264-MeM` played as HEVC, and Local Bypass could silently substitute a
    /// different file for the same episode (a 1.00 GB rip standing in for a
    /// 5.09 GB one, 2026-09-05). A quality label built from the title would have
    /// read "1080p" in both cases and been wrong about what reached the screen.
    /// This reads the screen.
    pub video_resolution: Option<String>,
    pub video_codec: Option<String>,
}

type SharedState = Arc<ServerState>;

/// The probed quality of whatever file a result currently resolves to, if it has
/// been probed. Never probes inline: a readiness poll must not block on ffprobe,
/// so `spawn_media_probe` fills the cache in the background and this reads it.
fn cached_media_quality(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
) -> Option<crate::transcode::MediaQuality> {
    let (path, _) = resolve_local_file_for_result(state, rid, pin)
        .or_else(|| resolve_local_file_lenient(state, rid, pin))?;
    let key = path.to_string_lossy().to_string();
    lock_recover(&state.media_probe).get(&key).cloned()
}

/// Opening progress follows verified contiguous bytes, never whole-file percent.
fn opening_progress_pct(bytes: u64, target: u64, ends_ok: bool, ready: bool) -> u32 {
    if ready {
        return 100;
    }
    if target == 0 {
        return 0;
    }
    (bytes.saturating_mul(90) / target).min(90) as u32 + if ends_ok { 9 } else { 0 }
}

/// Is this client reaching spela from OUTSIDE the home LAN, and therefore possibly
/// paying by the megabyte?
///
/// spela is LAN-only, so WireGuard is the only way in from mobile data or a
/// hotspot — which makes the source address a better signal than anything the
/// browser can tell us. `navigator.connection.effectiveType` measures SPEED, not
/// cost (fast 5G is indistinguishable from wifi), and its Safari support is
/// unconfirmed, which matters because the phone is the main case.
///
/// KNOWN IMPRECISION, accepted 2026-09-06: off-LAN is a SUPERSET of metered — a
/// laptop on a café's wifi also arrives over WireGuard and gets capped needlessly.
/// Erring frugal costs picture quality, erring the other way costs money, and the
/// UI toggle covers the difference.
///
/// An address in neither range is treated as ON-LAN. A LAN-only service reached
/// from an unrecognised address is far more likely to be a home device than a
/// metered one, and the failure direction there is a needless quality cut.
pub(crate) fn client_is_off_lan(addr: std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            // The fleet's WireGuard subnet. Home LAN is 192.168.1.x and loopback is
            // spela talking to itself; both are unmetered by construction.
            o[0] == 10
        }
        // No IPv6 is in play on this network; treating it as on-LAN keeps the
        // failure direction on the harmless side.
        std::net::IpAddr::V6(_) => false,
    }
}

/// Addresses on the home network or a VPN: loopback, the private IPv4 and IPv6
/// ranges, link-local, and the 100.64/10 range that Tailscale uses.
fn is_home_address(addr: std::net::IpAddr) -> bool {
    match addr.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            v6.is_loopback() || head & 0xfe00 == 0xfc00 || head & 0xffc0 == 0xfe80
        }
    }
}

/// Who a request came from, given the socket peer and the last `X-Forwarded-For`
/// header line. `None` when that cannot be known.
///
/// Behind a reverse proxy the socket peer is the PROXY and the client is only in
/// the header. Only the LAST value counts, the one the nearest proxy appended:
/// everything before it is whatever the caller typed. A header from a peer outside
/// the home network is ignored.
///
/// A proxy in a container that cannot see where a connection came from (Docker's
/// userland proxy: IPv6, or a request from the host itself) names its own
/// network's gateway, so that answer means "unknown".
pub(crate) fn client_address(
    peer: std::net::IpAddr,
    forwarded_for: Option<&str>,
) -> Option<std::net::IpAddr> {
    let peer = peer.to_canonical();
    let Some(header) = forwarded_for else {
        return Some(peer);
    };
    if !is_home_address(peer) {
        return Some(peer);
    }
    let client = header
        .rsplit(',')
        .next()?
        .trim()
        .parse::<std::net::IpAddr>()
        .ok()?
        .to_canonical();
    if let (std::net::IpAddr::V4(p), std::net::IpAddr::V4(c)) = (peer, client) {
        let (p, c) = (p.octets(), c.octets());
        if p[0] == 172 && (16..32).contains(&p[1]) && c[..2] == p[..2] && c[3] == 1 {
            return None;
        }
    }
    Some(client)
}

/// spela has no login: it answers the home network and the VPN, and nobody else.
fn is_home_request(peer: std::net::IpAddr, forwarded_for: Option<&str>) -> bool {
    is_home_address(peer) && client_address(peer, forwarded_for).is_some_and(is_home_address)
}

/// The last `X-Forwarded-For` header line; empty when it is not readable text.
fn last_forwarded_for(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .map(|v| v.to_str().unwrap_or(""))
}

/// The client address to judge for how much bandwidth to spend.
pub(crate) fn effective_client_ip(
    peer: std::net::IpAddr,
    forwarded_for: Option<&str>,
) -> std::net::IpAddr {
    // A VPN peer is itself the remote client, so it cannot claim to be on the LAN.
    if client_is_off_lan(peer) {
        return peer;
    }
    client_address(peer, forwarded_for).unwrap_or(peer)
}

/// Probed quality for an explicitly known path — the torrent's own file, which the
/// readiness handler already resolves. Preferred over the result-id form there:
/// a fresh torrent has no title-matched file on disk yet, so the bypass resolver
/// finds nothing and the loading panel showed no label at all for exactly the case
/// a label is most wanted (observed 2026-09-06).
fn cached_media_quality_at(
    state: &SharedState,
    path: Option<&std::path::Path>,
) -> Option<crate::transcode::MediaQuality> {
    let p = path?;
    let key = p.to_string_lossy().to_string();
    if lock_recover(&state.media_probe).get(&key).is_none() {
        spawn_media_probe_at(state, p.to_path_buf());
        return None;
    }
    lock_recover(&state.media_probe).get(&key).cloned()
}

/// Probe one known path, once. Same bounded-and-cached shape as the result-id form.
fn spawn_media_probe_at(state: &SharedState, path: std::path::PathBuf) {
    let key = path.to_string_lossy().to_string();
    {
        let mut m = lock_recover(&state.media_probe);
        if m.contains_key(&key) {
            return;
        }
        // Reserve nothing: a failed probe simply retries on a later poll, which is
        // correct while a torrent is still writing its header.
        let _ = &mut *m;
    }
    let state = state.clone();
    tokio::spawn(async move {
        if let Some(q) = crate::transcode::probe_media_quality(&path).await {
            lock_recover(&state.media_probe).insert(key, q);
        }
    });
}

/// The probe for a known path, run NOW when the cache has none. The readiness
/// handler otherwise never probes inline, but the one place it says `ready:true`
/// needs the verdict first: a complete Dolby Vision profile 5 file on disk read
/// as ready on the first poll, before the background probe had landed, and VLC
/// opened it green (2026-11-09). ~100-300 ms, once per file.
async fn media_quality_now(
    state: &SharedState,
    path: &std::path::Path,
) -> Option<crate::transcode::MediaQuality> {
    let key = path.to_string_lossy().to_string();
    if let Some(q) = lock_recover(&state.media_probe).get(&key).cloned() {
        return Some(q);
    }
    let q = crate::transcode::probe_media_quality(path).await?;
    lock_recover(&state.media_probe).insert(key, q.clone());
    Some(q)
}

/// The bytes said Dolby Vision profile 5 (`MediaQuality::dolby_vision_without_fallback`):
/// write it everywhere the name rule's verdict lives, so the release ranks and
/// shows as profile 5 from now on. Three homes: the pinned copy this play reads,
/// `last_search` (the search view's rows), and the persisted set every later
/// search consults before ranking. The readiness answer that follows is `dead`,
/// which the remote turns into a rotation to the next source with a note.
fn record_dolby_vision_p5(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
    path: &std::path::Path,
) {
    let mut hash = None;
    if let Some(key) = pin.identity() {
        let mut pins = lock_recover(&state.vlc_intents);
        if let Some((_, _, search)) = pins.get_mut(&key) {
            for r in search.results.iter_mut().filter(|r| r.id == rid) {
                r.dolby_vision_p5 = true;
                hash = Some(r.info_hash.to_ascii_lowercase());
            }
        }
    }
    if let Some(mut search) = AppState::load_last_search(&state.state_dir) {
        let mut touched = false;
        for r in search.results.iter_mut() {
            let same = r.id == rid && pin.ih.is_none_or(|ih| r.info_hash.eq_ignore_ascii_case(ih));
            if same {
                r.dolby_vision_p5 = true;
                hash.get_or_insert_with(|| r.info_hash.to_ascii_lowercase());
                touched = true;
            }
        }
        if touched {
            AppState::save_last_search(&state.state_dir, &search);
        }
    }
    let hash = hash
        .or_else(|| pin.ih.map(|h| h.to_ascii_lowercase()))
        .filter(|h| !h.is_empty());
    if let Some(h) = hash {
        let mut app = AppState::load(&state.state_dir);
        if app.dolby_vision_p5_infohashes.insert(h.clone()) {
            let _ = app.save(&state.state_dir);
        }
        tracing::warn!(
            "VLC: result #{} ({}) is Dolby Vision profile 5 in the bytes — marked, not served ({:?})",
            rid,
            &h[..8.min(h.len())],
            path
        );
    } else {
        tracing::warn!(
            "VLC: result #{} is Dolby Vision profile 5 in the bytes — not served ({:?}); no info hash to remember it by",
            rid,
            path
        );
    }
}

/// The readiness answer for a file whose bytes say profile 5: `dead`, so the
/// remote's rotation moves on, plus the reason, so it can say so and mark the row.
fn dolby_vision_p5_refusal() -> Json<Value> {
    Json(json!({
        "ready": false, "pct": 0, "dead": true, "dv_profile5": true,
        "phase": "Dolby Vision profile 5",
    }))
}

/// Probe the file a result resolves to, once. Lifetime: one bounded ffprobe that
/// completes on its own; the cache entry is what stops the ~1.5s readiness poll
/// from spawning another every tick.
fn spawn_media_probe(state: &SharedState, rid: usize, pin: VlcPin<'_>) {
    let Some((path, _)) = resolve_local_file_for_result(state, rid, pin)
        .or_else(|| resolve_local_file_lenient(state, rid, pin))
    else {
        return;
    };
    let key = path.to_string_lossy().to_string();
    if lock_recover(&state.media_probe).contains_key(&key) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        if let Some(q) = crate::transcode::probe_media_quality(&path).await {
            tracing::info!(
                "probed {:?}: {}x{} {} {:.1} Mbps",
                path,
                q.width,
                q.height,
                q.codec,
                q.bitrate_bps as f64 / 1_000_000.0
            );
            lock_recover(&state.media_probe).insert(key, q);
        }
    });
}

/// The decoder-reported label currently on record for `title`, if any.
///
/// Read before REPLACING `live_position` from a path that does not know it — a
/// Chromecast position tick, or a seek. Without this the label would blink out
/// every time the user scrubbed, which reads as "the quality changed" when
/// nothing did. Title-guarded so a different stream cannot inherit it.
fn carry_quality_label(state: &SharedState, title: &str) -> (Option<String>, Option<String>) {
    lock_recover(&state.live_position)
        .as_ref()
        .filter(|p| p.title == title)
        .map(|p| (p.video_resolution.clone(), p.video_codec.clone()))
        .unwrap_or((None, None))
}

/// 2026-07-04: snapshot of an in-progress stream setup, read by `/progress`.
#[derive(Clone)]
pub struct Warmup {
    pub title: String,
    /// librqbit torrent id when the source is a torrent; `None` for Local
    /// Bypass plays (no download — straight to the transcode pre-buffer).
    pub torrent_id: Option<u32>,
    /// Directory ffmpeg writes HLS segments into. FRESH segment count (written
    /// since `started_wall`) is the transcode-phase progress signal; the mtime
    /// filter ignores STALE `.ts` left by a prior transcode that would else
    /// mislabel the download phase as "transcoding".
    pub hls_dir: PathBuf,
    pub started_at: Instant,
    pub started_wall: SystemTime,
}

/// RAII: clears `state.warmup` on drop so no do_play return path can leak a
/// stale "still warming up" state to `/progress`.
struct WarmupGuard {
    state: SharedState,
}
impl Drop for WarmupGuard {
    fn drop(&mut self) {
        *lock_recover(&self.state.warmup) = None;
    }
}

/// Publish warmup state and return the RAII guard that clears it on drop.
/// The caller holds the guard in `do_play`'s top scope for the whole setup.
fn begin_warmup(
    state: &SharedState,
    title: Option<String>,
    torrent_id: Option<u32>,
    media_dir: &Path,
) -> WarmupGuard {
    *lock_recover(&state.warmup) = Some(Warmup {
        title: title.unwrap_or_else(|| "Loading…".into()),
        torrent_id,
        hls_dir: media_dir.join("transcoded_hls"),
        started_at: Instant::now(),
        started_wall: SystemTime::now(),
    });
    WarmupGuard {
        state: state.clone(),
    }
}

/// Answer to `<name>.local` over multicast DNS, at `ip`. The daemon returned
/// must be kept for as long as the name should resolve.
fn announce_local_name(name: &str, ip: &str, port: u16) -> anyhow::Result<mdns_sd::ServiceDaemon> {
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let service = mdns_sd::ServiceInfo::new(
        "_http._tcp.local.",
        name,
        &format!("{name}.local."),
        ip,
        port,
        None,
    )?;
    daemon.register(service)?;
    Ok(daemon)
}

pub async fn run_server(mut config: Config) -> anyhow::Result<()> {
    // Auto-detect a routable stream host fallback if not set in config.
    if config.stream_host.is_empty() {
        if let Some(host) = Config::detect_stream_host_fallback() {
            tracing::info!("Auto-detected stream host fallback: {}", host);
            config.stream_host = host;
        } else {
            tracing::warn!(
                "Could not auto-detect a stream host fallback. Set stream_host in config.toml"
            );
            config.stream_host = "127.0.0.1".into();
        }
    }

    // Apr 15, 2026: Chromecast hardcodes Google DNS (8.8.8.8 / 8.8.4.4) and
    // can NOT resolve LAN-only hostnames like `media-server.lan` even when the
    // user's other devices reach them through the LAN's recursive resolver
    // (AdGuard Home, dnsmasq, mDNS). spela's cast LOAD URL is built from
    // `stream_host`, so a hostname here means the receiver fetches a name
    // it can't resolve, the LOAD fails silently, and `player_state` stays
    // IDLE while the rest of the pipeline runs healthily into the void.
    // Warn loudly if the configured stream_host looks like a hostname so
    // the user knows to switch to a private LAN IP.
    if !config.stream_host.is_empty() {
        let looks_like_hostname = config
            .stream_host
            .chars()
            .any(|c| c.is_ascii_alphabetic() && c != ':')
            && !config.stream_host.starts_with('[');
        if looks_like_hostname {
            tracing::warn!(
                "stream_host = {:?} looks like a hostname. Chromecast hardcodes Google DNS and cannot resolve LAN hostnames; cast loads will silently fail with player_state=IDLE. Set stream_host to a private LAN IP (e.g. 192.168.1.x) for Chromecast targets to work.",
                config.stream_host
            );
        }
    }

    let state_dir = Config::state_dir();
    let media_dir = config.media_dir();
    std::fs::create_dir_all(&state_dir)?;

    // v3.7.9: one-shot HLS-cache LRU pass on startup — defends the cap
    // against a config-shrink between runs or an unclean prior exit.
    // No-op when caching is disabled (cap 0).
    if config.hls_cache_cap_mb > 0 {
        let mut md = media_dir.clone();
        if md.to_string_lossy().starts_with("~/") {
            if let Some(h) = dirs::home_dir() {
                md = h.join(md.strip_prefix("~/").unwrap());
            }
        }
        let md = std::fs::canonicalize(&md).unwrap_or(md);
        let evicted = crate::hls_cache::prune_cache_to_fit(
            &crate::hls_cache::cache_root(&md),
            config.hls_cache_cap_mb.saturating_mul(1024 * 1024),
        );
        if evicted > 0 {
            tracing::info!("HLS cache: startup LRU evicted {} stale entries", evicted);
        }
    }
    std::fs::create_dir_all(&media_dir)?;

    // librqbit is the only torrent backend since v3.3.0 (Apr 30, 2026 — Phase 3
    // dropped the optional webtorrent path after the Phase 2 live test
    // validated peer attach + end-to-end cast). Init is fail-fast: if the
    // Session can't bootstrap, surface the error and abort startup.
    tracing::info!("Initializing librqbit torrent engine");
    let torrent_engine = TorrentEngine::new(&media_dir, &state_dir, config.port)
        .await
        .context("librqbit engine bootstrap failed")?;
    tracing::info!(
        "librqbit engine ready; ffmpeg fetches /torrent/... via loopback (127.0.0.1:{}), \
         Chromecast fetches /hls/... via stream_host ({}:{})",
        config.port,
        config.stream_host,
        config.port
    );

    let stale_stream = reconcile_session_state_on_startup(&state_dir);

    // One-time: move legacy following.json `watched_through` baselines into the
    // watch-ledger (the single source of truth for progress). Idempotent — no-op
    // after the first run (gated on schema_version). See following::migrate_if_needed.
    crate::following::migrate_if_needed(&state_dir);

    let search_engine =
        SearchEngine::new(config.tmdb_api_key.clone(), config.mdblist_api_key.clone());
    let cast = Mutex::new(CastController::new(
        &state_dir,
        config.known_devices.clone(),
    ));
    let port = config.port;
    let announce_name = config.announce_name.clone();
    let (announce_ip, announce_port) = (config.stream_host.clone(), config.port);
    let host = config.host.clone();
    let host_allowlist = compute_host_allowlist(&config);
    tracing::info!(
        "Host-header allowlist active: {} entries",
        host_allowlist.len()
    );

    let state = Arc::new(ServerState {
        config,
        search_engine,
        cast,
        state_dir,
        media_dir,
        ffmpeg_pid: Mutex::new(None),
        playback: PlaybackControl::default(),
        torrent_engine,
        host_allowlist,
        warmup: Mutex::new(None),
        media_dur: Mutex::new(HashMap::new()),
        vlc_first_poll: Mutex::new(HashMap::new()),
        vlc_buffer_progress: Mutex::new(HashMap::new()),
        vlc_intents: Mutex::new(HashMap::new()),
        vlc_raced: Mutex::new(HashMap::new()),
        vlc_rivals: Mutex::new(HashMap::new()),
        prepared: Mutex::new(HashMap::new()),
        starts: Mutex::new(HashMap::new()),
        sub_warmed: Mutex::new(HashSet::new()),
        sub_fetch: tokio::sync::Mutex::new(()),
        sub_missing: Mutex::new(HashMap::new()),
        tv_file: Mutex::new(None),
        tv_play_number: Default::default(),
        streaming: Mutex::new(Default::default()),
        metered: Mutex::new(Default::default()),
        media_probe: Mutex::new(HashMap::new()),
        serving_path: Mutex::new(None),
        live_position: Mutex::new(None),
        last_segment_hit: Mutex::new(None),
        vlc_activity: Mutex::new(None),
        vlc_commands: Mutex::new(Vec::new()),
        vlc_torrents: Mutex::new(Vec::new()),
        last_prune: Mutex::new(None),
    });
    if !state.config.appletv_helper.is_empty() {
        *lock_recover(&state.streaming) = crate::streaming::Tracker::load(&state.state_dir);
        tokio::spawn(watch_apple_tv(
            state.config.appletv_helper.clone(),
            state.config.port,
        ));
    }

    // 2026-08-23: background cap-enforcement sweep. The per-play prune inside
    // `start_torrent_for_play` covers every download path, but a periodic
    // sweep is the path-agnostic safety net: it enforces MAX_MEDIA_MB even if
    // a future download path forgets to prune (the durable cure for the
    // "Open-in-VLC downloaded uncapped to 48 GB" incident — that path never
    // pruned because only do_play did). Protects the currently-cast title
    // (CurrentStream); an in-flight VLC download is protected by recency
    // (newest mtime → never LRU-evicted). Runs in spawn_blocking so the
    // read_dir + du never stall the axum runtime.
    {
        let sweep_state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
            tick.tick().await; // consume the immediate first tick; startup already prunes on first play
            loop {
                tick.tick().await;
                let active = AppState::load(&sweep_state.state_dir)
                    .current
                    .map(|c| c.title)
                    .unwrap_or_default();
                prune_media(&sweep_state, &active, true).await;
                // Keep the host floor too (2026-11-22): the backup repositories
                // growing on the same disk must not leave spela refusing plays.
                free_space_for_play(&sweep_state, 0).await;
            }
        });
    }

    // Daily score-cache refresh (2026-11-22): the To-Watch and Recommended lists now
    // arrive with their scores attached from this cache, so keep it warm in the
    // background instead of making the first visitor after a quiet spell wait.
    {
        let refresh_state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            loop {
                refresh_title_meta_cache(&refresh_state).await;
                tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
            }
        });
    }

    // The new-releases list (see fresh.rs): gather it again once the stored
    // answer is a day old. Soon after the first start ever, when there is nothing to show.
    {
        let fresh_state = state.clone();
        tokio::spawn(async move {
            let first = if load_fresh().fetched_at == 0 {
                20
            } else {
                180
            };
            tokio::time::sleep(std::time::Duration::from_secs(first)).await;
            loop {
                let mut wait = 3600;
                if unix_now().saturating_sub(load_fresh().fetched_at) >= FRESH_MAX_AGE_SECS {
                    match refresh_fresh_picks(&fresh_state).await {
                        Ok(n) => tracing::info!("fresh picks: {n} titles listed"),
                        Err(e) => {
                            tracing::warn!("fresh picks: {e}");
                            let mut store = load_fresh();
                            store.last_error = Some(e);
                            save_fresh_json("fresh_picks.json", &store);
                            wait = 6 * 3600;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
        });
    }

    // SEED UNTIL WATCHED (2026-09-09, Fredrik's rule). A finished download keeps
    // sharing — that is the decent default and it is what keeps thin swarms alive for
    // everyone else. What was never decided was seeding, forever, things nobody is
    // going to watch. So a finished torrent stops when its episode reaches the watch
    // ledger, and the pruner ends the rest by taking the files.
    //
    // Bounded regardless by the 100 Mbit/s upload ceiling in the engine, so even a
    // mis-derived title costs bandwidth we have rather than the whole uplink.
    //
    // Its own timer rather than a ride on the 5-minute disk sweep: the check is an
    // in-memory scan plus one ledger read. A timer at all because the finished state
    // arrives asynchronously inside librqbit, so a hook at completion races it and
    // loses.
    //
    // Lifetime: permanent by design, like the disk sweep above — it ends with the
    // process, and its purpose is stated here.
    // 2026-11-04: which torrents are audiobooks, saved across restarts.
    crate::audiobook::load(&state.state_dir);
    // 2026-11-04: seeding yields to other traffic on the line (src/uplink.rs).
    // Lifetime: permanent by design, off with `uplink_governor = false`.
    if state.config.uplink_governor {
        crate::uplink::spawn(state.torrent_engine.clone());
    }
    {
        let seed_guard_state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                stop_seeding_what_has_been_watched(&seed_guard_state).await;
            }
        });
    }

    // Release checks run without a browser open. The shared per-episode cache
    // enforces 15 minutes on release day, hourly for two days, then stops. This
    // only queries source metadata: no torrent is added and playback is untouched.
    {
        let release_state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let app = AppState::load(&release_state.state_dir);
                for show in crate::following::load().shows {
                    let watched = app
                        .derive_watched_through(show.imdb_id.as_deref(), &show.title)
                        .unwrap_or((0, 0));
                    release_state
                        .search_engine
                        .tv_status_sources(
                            show.tmdb_id,
                            crate::search::SourceCheckMode::Background,
                            watched,
                            &show.seen_seasons,
                        )
                        .await;
                }
            }
        });
    }

    // 2026-07-13 (slice 5): background watch tracker — polls house Chromecasts,
    // stages near-complete non-spela sessions for Fredrik to confirm on load.
    spawn_chromecast_tracker(state.clone());

    // May 1, 2026 (Wilderpeople movie-night DEFINITIVE root cause): CORS
    // origin must be `Any` for Chromecast/Cast Receiver playback to work.
    // The H2 commit (Apr 30, 14671d4) tightened CORS from `allow_origin(Any)`
    // to a specific-origin LAN allowlist; that dropped
    // `Access-Control-Allow-Origin: *` from m3u8 responses when the
    // request's Origin header didn't match the allowlist. Cast Receiver
    // apps run on `https://www.gstatic.com/cast/...` and use MSE-based
    // HLS playback — MSE strictly enforces CORS on cross-origin manifest
    // fetches. Without the Allow-Origin header echoed back, MSE rejects
    // the manifest → LOAD_FAILED → idle_reason=ERROR (no further detail).
    //
    // Bisect: pre-H2 (7445530) returns `access-control-allow-origin: *`
    // and plays in 2s; H2 (14671d4) returns no Allow-Origin header and
    // fails immediately on the receiver side.
    //
    // Why reverting to Any is security-acceptable here:
    //   - Host-header allowlist (`require_host_header`) is the PRIMARY
    //     DNS-rebinding defense per H2's own design comment. A malicious
    //     LAN page using DNS rebinding sets `Host: malicious.com` — which
    //     the allowlist (localhost / 127.0.0.1 / media-server.lan / stream_host)
    //     does NOT match → 403 BEFORE the request reaches any handler.
    //     CORS never enters the picture for this attack class.
    //   - Spela has no browser UI, no cookies, no auth, no per-user state.
    //     CORS-only attacks (where the attacker has a valid Host header
    //     somehow) have no exfiltration target on spela's surface.
    //   - /torrent/* stays loopback-restricted (H4) independently of CORS.
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS, Method::DELETE])
        .allow_headers(Any);

    let app = Router::new()
        .route("/search", get(handle_search))
        .route("/speedtest", get(handle_speedtest))
        .route("/link", post(handle_link))
        .route("/play", post(handle_play))
        .route("/play/start", post(handle_play_start))
        .route("/play/jobs/{id}", get(handle_play_job))
        .route("/stop", post(handle_stop))
        .route("/status", get(handle_status))
        .route("/progress", get(handle_progress))
        .route("/pause", post(handle_pause))
        .route("/resume", post(handle_resume))
        .route("/seek", post(handle_seek))
        .route("/seek-retranscode", post(handle_seek_retranscode))
        .route("/volume", post(handle_volume))
        .route("/next", post(handle_next))
        .route("/prev", post(handle_prev))
        .route("/targets", get(handle_targets))
        .route("/tv/play", post(handle_tv_play))
        .route("/tv/control", post(handle_tv_control))
        .route("/tv/{name}", get(handle_tv_file))
        .route("/streaming", get(handle_streaming))
        .route("/streaming/report", post(handle_streaming_report))
        .route("/streaming/open", post(handle_streaming_open))
        .route("/streaming/remove", post(handle_streaming_remove))
        .route("/history", get(handle_history))
        .route("/recent", get(handle_recent))
        .route("/watched", get(handle_watched))
        .route("/watched-add", post(handle_watched_add))
        .route("/watched-remove", post(handle_watched_remove))
        .route("/watched-rate", post(handle_watched_rate))
        .route("/watched-backfill-ids", post(handle_watched_backfill_ids))
        .route("/pending-watched", get(handle_pending_watched))
        .route(
            "/pending-watched/resolve",
            post(handle_pending_watched_resolve),
        )
        .route(
            "/watchlist",
            get(handle_watchlist).post(handle_watchlist_add),
        )
        .route("/title-meta", get(handle_title_meta))
        .route("/pick/next", post(handle_pick_next))
        .route("/fresh", get(handle_fresh))
        .route("/fresh/dismiss", post(handle_fresh_dismiss))
        .route(
            "/show-notes",
            get(handle_show_notes).post(handle_show_notes_set),
        )
        // Unified "what do I watch now" home surface (Continue + New Episodes +
        // Recommended). NOT `/queue` — that's the play-FIFO auto-fire list.
        .route("/home", get(handle_home))
        .route(
            "/recommendations",
            get(handle_recommendations).post(handle_recommendations_set),
        )
        .route("/following", get(handle_following))
        .route("/up-next", get(handle_up_next))
        .route("/show-progress", get(handle_show_progress))
        .route("/following/mark", post(handle_following_mark))
        .route("/following/add", post(handle_following_add))
        .route("/following/remove", post(handle_following_remove))
        .route("/continue/remove", post(handle_continue_remove))
        .route(
            "/following/seen-seasons",
            post(handle_following_seen_seasons),
        )
        .route("/position", post(handle_position))
        .route("/poster/{size}/{file}", get(handle_poster))
        // Web-remote My Library (US-3): aggregate curated collection
        // (local library_dirs + remote serve-library origins).
        .route("/library", get(handle_library))
        .route("/library/files", get(handle_library_files))
        .route("/library/vlc.m3u", get(handle_vlc_library_playlist))
        // 2026-11-04: podcasts (Apple's directory + the show's own RSS feed) and
        // audiobooks (title search over three torrent indexes). src/podcast.rs,
        // src/audiobook.rs; the handlers sit after handle_vlc_library_playlist.
        .route("/podcast/search", get(handle_podcast_search))
        .route("/podcast/episodes", get(handle_podcast_episodes))
        .route("/podcast/vlc.m3u", get(handle_podcast_playlist))
        .route("/podcast/cast", post(handle_podcast_cast))
        .route("/audiobook/search", get(handle_audiobook_search))
        .route("/audiobook/start", post(handle_audiobook_start))
        .route("/audiobook/{id}/files", get(handle_audiobook_files))
        .route("/audiobook/{id}/open.m3u", get(handle_audiobook_playlist))
        .route("/audiobook/{id}/file/{idx}", get(handle_audiobook_file))
        .route("/audiobook/{id}/cast", post(handle_audiobook_cast))
        .route("/audiobook/remove", post(handle_audiobook_remove))
        .route("/audio/control", post(handle_audio_control))
        .route(
            "/queue",
            get(handle_queue_list)
                .post(handle_queue_add)
                .delete(handle_queue_clear),
        )
        .route("/config", get(handle_get_config).post(handle_set_config))
        .route("/cast-info", post(handle_cast_info))
        .route("/stream/transcode", get(handle_transcode_stream))
        // HLS streaming endpoints (Apr 15, 2026 rework — proper Chromecast support).
        // The route layout MUST match the URLs the HLS manifest produces:
        // ffmpeg's HLS muxer emits relative segment paths (e.g. `seg_00000.ts`),
        // which Chromecast resolves against the playlist URL. Playlist is at
        // /hls/playlist.m3u8 → segments resolve to /hls/seg_00000.ts, so the
        // segment route must live directly at /hls/{segment}, NOT /hls/segment/{segment}.
        // axum 0.8's matchit router gives literal routes precedence over the
        // {segment} capture, so they don't collide.
        //
        // The cast LOAD URL is /hls/master.m3u8 (NOT playlist.m3u8): older
        // Chromecast firmwares (CrKey 1.56) won't load a media playlist
        // directly without explicit CODECS / RESOLUTION / BANDWIDTH hints.
        // The master playlist is generated synthetically in handle_hls_master
        // and references the ffmpeg-written media playlist by relative path.
        // 2026-07-13: "Open in VLC" — serve any resolved on-disk source raw
        // (Range) for direct VLC playback (native HEVC/DV, full seek, no HLS).
        // The DLNA headers let a TV pause and seek; VLC ignores them.
        .route(
            "/vlc/{id}/stream",
            get(handle_vlc_stream).layer(axum::middleware::map_response(with_dlna_headers)),
        )
        .route("/vlc/{id}/ready", get(handle_vlc_ready))
        .route("/vlc/{id}/open.m3u", get(handle_vlc_playlist))
        .route("/vlc/{id}/sub.srt", get(handle_vlc_sub))
        .route("/vlc/gone", post(handle_vlc_gone))
        .route("/vlc/control", post(handle_vlc_control))
        .route("/vlc/pending", get(handle_vlc_pending))
        .route("/vlc/enqueue-next", post(handle_vlc_enqueue_next))
        .route("/vlc/episode/stream", get(handle_vlc_episode_stream))
        .route("/hls/master.m3u8", get(handle_hls_master))
        .route("/hls/playlist.m3u8", get(handle_hls_playlist))
        .route("/hls/init.mp4", get(handle_hls_init))
        .route("/hls/{segment}", get(handle_hls_segment))
        // v3.7.9 HLS cache HIT: serve a COMPLETE cached set unchanged
        // (master.m3u8 → stream_0/1.m3u8 → seg_*.ts). The Chromecast gets
        // ffmpeg's REAL multi-variant master — no synthetic-master
        // reconciliation (that was the v3.5.1 blocker; resolved by
        // serving the cached files verbatim through their own route).
        .route("/hls_cache/{key}/{file}", get(handle_hls_cache_file))
        // Bare / → the web remote (so http://spela.home works portless).
        .route("/", get(handle_root_redirect))
        // Web-remote SPA (served same-origin, no-build single asset —
        // mirrors the cast-receiver static pattern). See web-remote spec.
        .route("/remote", get(handle_remote_html))
        // Custom Cast Receiver endpoints
        .route("/cast-receiver.html", get(handle_cast_receiver_html))
        .route("/cast-receiver/intro.mp4", get(handle_cast_receiver_intro))
        .route("/cast-receiver/subs.vtt", get(handle_cast_receiver_subs))
        .route("/api/cast-config", get(handle_cast_config))
        .route("/api/seek-restart", post(handle_seek_restart))
        .route(
            "/api/position",
            get(handle_get_position).post(handle_save_position),
        )
        .route("/api/position/reset", post(handle_reset_position))
        .route("/api/retry", post(handle_retry))
        // Apr 30, 2026: librqbit-backed torrent streaming. Replaces webtorrent's
        // separate :8888 HTTP server with a route on spela's existing axum
        // router. ffmpeg is the only consumer; it issues `Range: bytes=N-`
        // requests as it transcodes, and librqbit re-prioritizes pieces around
        // the requested offset. See `torrent_stream.rs` for the Range parser
        // (full RFC 7233 coverage, 19 unit tests).
        // Apr 30, 2026 (security audit H4): librqbit stream endpoint
        // restricted to loopback via a sub-router. The only legitimate
        // consumer is ffmpeg, which always runs on the same host as spela.
        // Chromecast hits /hls/* (the transcoded output), NEVER /torrent/*
        // (the raw librqbit-served bytes). DoS via Range-flooding and
        // exfiltration of in-progress torrent contents both require
        // non-loopback access; the per-route layer closes that surface.
        .merge(
            Router::new()
                .route(
                    "/torrent/{id}/stream/{file_idx}",
                    get(handle_torrent_stream),
                )
                .layer(axum::middleware::from_fn(require_loopback_source)),
        )
        // Apr 30, 2026 (H2): Host-header allowlist applied to ALL routes.
        // Order matters: middleware runs in reverse (CORS-then-host means
        // host check runs first per request). DNS-rebinding attacks set
        // a non-allowlisted Host; rejected with 403 before any handler.
        // This is the PRIMARY DNS-rebinding defense; CORS (now permissive
        // again per the May 1 fix) was only belt-and-suspenders that
        // turned out to break Chromecast/MSE.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_host_header,
        ))
        .layer(cors)
        // Added last, so it runs first: nothing from outside the home network or
        // the VPN reaches any route (see `require_home_client`).
        .layer(axum::middleware::from_fn(require_home_client))
        .with_state(state.clone());

    // Aug 4 2026 (Tier B graceful-restart): if a recent Chromecast stream was
    // interrupted by this restart, auto-resume it in the background once we're
    // serving. Fail-safe + Chromecast-scoped (see `maybe_resume_stream_on_boot`).
    if let Some(prev) = stale_stream {
        maybe_resume_stream_on_boot(state.clone(), prev);
    }

    let bind_addresses = compute_bind_addresses(&host, port);
    tracing::info!(
        "Endpoints: /search /play /stop /status /pause /resume /seek /volume /next /prev /targets /history /config"
    );

    // May 1, 2026: dual-bind when `host` is a specific non-loopback address
    // (e.g. `192.168.1.10` per the server's systemd unit). See
    // `compute_bind_addresses` doc-comment for the full rationale. Without
    // this, ffmpeg's hardcoded `http://127.0.0.1:7890/torrent/...` URL gets
    // connection-refused when admin pins the listener to a LAN IP only,
    // which silently breaks every cast (Wilderpeople movie-night incident).
    //
    // Apr 30, 2026 (H4): `into_make_service_with_connect_info` is required
    // so `require_home_client` and `require_loopback_source` can extract
    // `ConnectInfo<SocketAddr>` and check the source IP. axum's default
    // `Router::into_make_service` doesn't expose ConnectInfo; without this
    // swap the middleware would 500 on every request to /torrent/*.
    let make_service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();

    // Aug 4, 2026 — graceful restart: if systemd handed us listening sockets via
    // socket activation (the `spela.socket` unit + `listenfd`), SERVE ON THOSE so
    // the port never drops across a restart. The new process inherits the same
    // socket; in-flight HLS/byte-range clients just retry and reconnect (no
    // "connection refused"). Falls back to binding the addresses directly when NOT
    // under socket activation (CLI `spela server`, the test instance, non-systemd).
    // Held until the server ends: dropping it would withdraw the name.
    let _local_name = (!announce_name.is_empty())
        .then(|| announce_local_name(&announce_name, &announce_ip, announce_port))
        .and_then(|r| {
            r.map_err(|e| tracing::warn!("Could not announce {announce_name}.local: {e}"))
                .ok()
        });
    let mut listeners: Vec<tokio::net::TcpListener> = Vec::new();
    let mut lf = listenfd::ListenFd::from_env();
    let mut idx = 0;
    while let Ok(Some(std_listener)) = lf.take_tcp_listener(idx) {
        std_listener
            .set_nonblocking(true)
            .context("set_nonblocking on inherited socket")?;
        let l =
            tokio::net::TcpListener::from_std(std_listener).context("adopt inherited socket")?;
        if let Ok(a) = l.local_addr() {
            tracing::info!(
                "spela server serving on inherited (socket-activated) socket http://{}",
                a
            );
        }
        listeners.push(l);
        idx += 1;
    }
    if listeners.is_empty() {
        for addr in &bind_addresses {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("failed to bind {}", addr))?;
            tracing::info!("spela server listening on http://{}", addr);
            listeners.push(listener);
        }
    }

    let mut tasks = tokio::task::JoinSet::new();
    for listener in listeners {
        let svc = make_service.clone();
        // Graceful shutdown on SIGTERM (systemd sends it on stop/restart): stop
        // accepting new connections + let in-flight requests finish, then exit.
        // Paired with socket activation this makes a redeploy near-seamless for
        // HLS clients. systemd `TimeoutStopSec` bounds the drain (then SIGKILL).
        tasks.spawn(async move {
            axum::serve(listener, svc)
                .with_graceful_shutdown(shutdown_signal())
                .await
        });
    }
    // If any listener task exits (error or shutdown), surface the result.
    // Movie-night-affecting failures should be visible, not silent.
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(Ok(())) => {} // clean shutdown of one listener; others may continue
            Ok(Err(e)) => return Err(e.into()),
            Err(e) => return Err(anyhow::anyhow!("listener task panicked: {}", e)),
        }
    }
    Ok(())
}

/// Aug 4, 2026 — resolves when the process receives SIGTERM (systemd stop/
/// restart) or Ctrl-C, driving axum's `with_graceful_shutdown`.
async fn shutdown_signal() {
    use tokio::signal;
    let terminate = async {
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
        #[cfg(unix)]
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!("could not install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };
    tokio::select! {
        _ = terminate => tracing::info!("SIGTERM received — graceful shutdown"),
        _ = ctrl_c => tracing::info!("Ctrl-C received — graceful shutdown"),
    }
}

/// Apr 30, 2026 (security audit H3): acquire a Mutex guard, recovering
/// from `PoisonError` rather than panicking. The original `.lock().unwrap()`
/// pattern caused today's rustls-panic cascade — a librqbit thread panicked
/// while holding the cast Mutex (PoisonError-poisoned it) → every
/// subsequent `.lock().unwrap()` on the same Mutex panicked too → cascade
/// across all axum tasks until the user restarted spela. With recovery,
/// post-panic state is treated as "potentially inconsistent but accessible"
/// (the contract `PoisonError::into_inner` provides). Callers MAY observe
/// stale state, which is strictly better than the entire server cascading
/// down.
fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        tracing::error!("Mutex poisoned, recovering — a prior thread panicked while holding it");
        e.into_inner()
    })
}

/// Apr 30, 2026 (security audit H2): compute the effective Host-header
/// allowlist for the server. Always includes loopback (`localhost`,
/// `127.0.0.1`) and the canonical fleet hostname (`media-server.lan`); adds
/// `stream_host` if non-empty (Chromecast LAN endpoint); appends
/// `config.allowed_hosts` for custom deployments. Returned as a HashSet
/// for O(1) lookup in the per-request middleware. Pure function so the
/// allowlist composition is testable.
/// May 1, 2026 (Wilderpeople movie-night fallout, second bug): pure helper
/// for cold-start IDLE protection in `cast_health_monitor`. Returns true
/// when an IDLE state should be treated as "cast LOAD still in progress"
/// rather than "media died." Three conditions all required:
///   1. `media_session_id == None` — receiver hasn't acknowledged LOAD
///      with a session ID yet, so playback hasn't actually begun
///   2. `prev_player_state_upper` is None or another IDLE-class state —
///      we've never seen the stream in PLAYING/BUFFERING, so this can't
///      be a post-playing death
///   3. `stream_age_secs < cold_start_window_secs` — within the budget
///      for legitimate Default Media Receiver cold-start (25-60s observed)
///
/// Mirrors the existing `evaluate_buffering_state` startup-window protection
/// — applies the same Apr 18 philosophy ("don't auto-kill transient states")
/// to the IDLE path. Without this, the cast_health_monitor kills cold-
/// starting Chromecasts at stream_age=20s, well before the receiver has
/// finished initializing the HLS pipeline.
pub(crate) fn is_idle_in_cold_start_window(
    media_session_id: Option<i32>,
    prev_player_state_upper: Option<&str>,
    stream_age_secs: u64,
    cold_start_window_secs: u64,
) -> bool {
    let prev_is_idle_class = match prev_player_state_upper {
        None => true,
        Some(s) => s == "IDLE" || s == "UNKNOWN" || s.is_empty(),
    };
    media_session_id.is_none() && prev_is_idle_class && stream_age_secs < cold_start_window_secs
}

/// May 1, 2026 (Wilderpeople movie-night fallout): compute the set of TCP
/// addresses the HTTP listener should bind to. Always includes loopback
/// (`127.0.0.1`) when `host` is a specific non-loopback address, so internal
/// subprocesses (ffmpeg's torrent fetch via `/torrent/...`, queue auto-fire's
/// self-call to `/play`) can reach the server regardless of how `--host` is
/// configured. Skips the loopback bind when `host` is itself loopback or the
/// wildcard (already covers loopback).
///
/// Why this design: when admin runs `spela server --host 192.168.1.10` to
/// keep the LAN-only bind explicit (the server is the router; `0.0.0.0` would
/// bind WAN too and rely solely on iptables to drop it), a single-bind
/// listener leaves `/torrent/*` unreachable from spela's own ffmpeg
/// subprocess — which calls `http://127.0.0.1:7890/torrent/...` per
/// `torrent_engine.rs`. Dual-bind preserves the LAN-only intent (no WAN
/// exposure) AND makes loopback URLs work without per-call-site host
/// rewriting. The `/torrent/*` route already has a `require_loopback_source`
/// middleware (defense layer 3) so the LAN-bound side cannot leak torrent
/// bytes; this function only enables the loopback side that middleware
/// presupposes.
pub(crate) fn compute_bind_addresses(host: &str, port: u16) -> Vec<String> {
    let primary = format!("{}:{}", host, port);
    let h = host.trim();
    // Already loopback or wildcard → single bind covers loopback.
    if h.is_empty()
        || h == "127.0.0.1"
        || h == "0.0.0.0"
        || h == "localhost"
        || h == "::"
        || h == "::1"
        || h == "[::]"
        || h == "[::1]"
    {
        return vec![primary];
    }
    // Specific non-loopback address → also bind loopback.
    vec![format!("127.0.0.1:{}", port), primary]
}

pub(crate) fn compute_host_allowlist(config: &Config) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    set.insert("localhost".into());
    set.insert("127.0.0.1".into());
    if !config.stream_host.is_empty() {
        set.insert(config.stream_host.clone());
    }
    if !config.announce_name.is_empty() {
        set.insert(format!(
            "{}.local",
            config.announce_name.to_ascii_lowercase()
        ));
    }
    for h in &config.allowed_hosts {
        if !h.is_empty() {
            set.insert(h.clone());
        }
    }
    set
}

/// Strip the `:port` suffix (if any) from a Host header value. Pure helper
/// so the parsing is unit-testable.
pub(crate) fn parse_host_header(raw: &str) -> &str {
    // IPv6 form: `[::1]:7890`. Keep the bracketed address; only strip the
    // trailing `:port` after the closing bracket. `end` is the index of `]`
    // within `rest` (after stripping the leading `[`); add 1 to account for
    // the stripped `[`, then +1 again to include `]` in the substring.
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &raw[..end + 2];
        }
    }
    match raw.rfind(':') {
        Some(idx) => &raw[..idx],
        None => raw,
    }
}

/// Apr 30, 2026 (security audit H4): only loopback may hit
/// `/torrent/{id}/stream/{file_idx}`. ffmpeg is the sole legitimate
/// consumer and runs in-process. Rejects 403 for any non-loopback source IP.
async fn require_loopback_source(
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    req: Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    if addr.ip().is_loopback() {
        Ok(next.run(req).await)
    } else {
        tracing::warn!("/torrent/* rejected from non-loopback source: {}", addr);
        Err(StatusCode::FORBIDDEN)
    }
}

/// The outermost check on every route. spela has no login, and a reverse proxy
/// that also serves public sites forwards anyone who sends the right Host name,
/// so the Host allowlist below does not keep the internet out. This does.
async fn require_home_client(
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    req: Request,
    next: Next,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    let forwarded = last_forwarded_for(req.headers());
    if !is_home_request(peer.ip(), forwarded) {
        tracing::warn!(
            "Refused a request from outside the home network: peer {}, client {:?}",
            peer.ip(),
            client_address(peer.ip(), forwarded)
        );
        return Err((
            StatusCode::FORBIDDEN,
            "spela answers the home network and VPN only\n",
        ));
    }
    Ok(next.run(req).await)
}

/// Host-header allowlist middleware. Rejects requests whose Host header
/// (with port stripped) isn't in the configured allowlist. The primary
/// defense against DNS rebinding from any browser tab on the LAN.
async fn require_host_header(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    let host_header = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;
    let host_only = parse_host_header(host_header);
    if state.host_allowlist.contains(host_only) {
        Ok(next.run(req).await)
    } else {
        tracing::warn!("Host-header rejected: {:?} not in allowlist", host_only);
        Err(StatusCode::FORBIDDEN)
    }
}

/// Clear stale `current` stream entries on startup. The librqbit Session
/// always boots fresh — no torrents inherited from prior runs — so any
/// non-zero `pid` (which represents a `TorrentId`) recorded in
/// `app_state.current` is by definition stale and gets cleared. `pid == 0`
/// is Local Bypass (no worker); we can't easily tell from disk whether
/// ffmpeg/HLS state is still meaningful, so we conservatively clear that
/// too. Belt-and-suspenders: kill any lingering Node webtorrent processes
/// from pre-v3.3.0 deployments that may still be running after an upgrade.
fn reconcile_session_state_on_startup(state_dir: &PathBuf) -> Option<CurrentStream> {
    let mut app_state = AppState::load(state_dir);
    // Aug 4 2026 — take (not just clear) the stale stream so run_server can decide
    // to AUTO-RESUME a recent interrupted cast (Tier B graceful-restart). The
    // librqbit Session + ffmpeg are gone after a restart, so `current` is stale as
    // a LIVE record regardless — but it carries everything needed to re-establish
    // the play (magnet, target:device, imdb, ss_offset).
    let stale = app_state.current.take();
    if stale.is_some() {
        tracing::warn!("Clearing stale current stream on startup (fresh librqbit session)");
        let _ = app_state.save(state_dir);
    }
    let killed = torrent::kill_lingering_webtorrent_workers();
    if !killed.is_empty() {
        tracing::warn!(
            "Terminated lingering pre-v3.3.0 webtorrent workers on startup: {:?}",
            killed
        );
    }
    // webtorrent.pid is obsolete since v3.3.0; remove if present.
    let _ = std::fs::remove_file(state_dir.join("webtorrent.pid"));
    stale
}

/// Aug 4 2026 (Tier B graceful-restart): auto-resume a recent CHROMECAST stream
/// that a restart interrupted. Reconstructs the play from the persisted
/// `CurrentStream` (magnet + `target` = `"chromecast:<device>"` + resume position)
/// and re-invokes `do_play` in the background once the server is serving.
///
/// Scoped + fail-safe by design: only Chromecast (Open-in-VLC sets no
/// `CurrentStream`; browser-direct hls.js self-recovers), only recent streams
/// (≤ 3 h, so a boot hours later doesn't blast an old cast onto the TV), only when
/// `SPELA_NO_RESUME` is unset. Any failure just leaves "nothing playing" — never
/// worse than the pre-Tier-B behavior of clearing + forgetting.
fn maybe_resume_stream_on_boot(state: SharedState, prev: CurrentStream) {
    let no_resume = std::env::var("SPELA_NO_RESUME").is_ok();
    let Some(device) = boot_resume_device(&prev, Utc::now(), no_resume) else {
        tracing::info!(
            "boot-resume: not resuming '{}' (target={}; needs a recent chromecast + magnet, and SPELA_NO_RESUME unset)",
            prev.title, prev.target
        );
        return;
    };
    tokio::spawn(async move {
        // Let the listeners start accepting before we re-establish (ffmpeg fetches
        // torrent pieces over the loopback listener).
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        // Resume from the furthest-watched HWM if we have one, else the prior -ss.
        let hwm = AppState::load(&state.state_dir)
            .get_position(prev.imdb_id.clone(), Some(prev.title.clone()));
        let seek_to = if hwm > 1.0 { hwm } else { prev.ss_offset };
        tracing::info!(
            "boot-resume: re-establishing cast '{}' → {} from {:.0}s",
            prev.title,
            device,
            seek_to
        );
        let mut req = PlayRequest {
            magnet: Some(prev.magnet.clone()),
            result_id: None,
            target: Some("chromecast".into()),
            cast_name: Some(device),
            title: Some(prev.title.clone()),
            file_index: None,
            no_subs: Some(!prev.has_subtitles),
            no_intro: Some(true), // resuming mid-episode — never replay the intro bumper
            smooth: Some(prev.smooth),
            subtitle_lang: prev.subtitle_lang.clone(),
            imdb_id: prev.imdb_id.clone(),
            show: prev.show.clone(),
            season: prev.season,
            episode: prev.episode,
            seek_to: Some(seek_to),
            duration: prev.duration,
            quality: prev.quality.clone(),
            size: prev.size.clone(),
            poster_url: prev.poster_url.clone(),
            allow_marked: None,
            burn_subs: None,
        };
        let r = play_request(&state, &mut req, SourceFallback::None).await;
        if let Some(err) = r.0.get("error").and_then(|e| e.as_str()) {
            tracing::warn!(
                "boot-resume: do_play returned error (leaving idle): {}",
                err
            );
        }
    });
}

/// Minimum age of a cache entry before the free-space eviction may take it. A
/// download in flight keeps changing its mtime, and one that just finished is
/// probably about to be watched.
const EVICT_MIN_AGE_SECS: u64 = 2 * 3600;

/// Delete the oldest, largest cache entries until the host filesystem has its
/// safety floor plus `incoming_mb` free, so a new play is made room for rather than
/// refused (2026-11-22, Fredrik: "make it delete the oldest and largest media to fit
/// anything new requested"). Best effort: whatever cannot be evicted (the title being
/// cast, the VLC torrent, anything younger than `EVICT_MIN_AGE_SECS`) stays, and
/// `check_space` then refuses as before.
///
/// Each victim's torrents are stopped with `delete_files = true` FIRST. Removing the
/// file under librqbit leaves its blocks allocated while the torrent holds it open, so
/// a bare `remove_file` freed nothing until the next restart.
async fn free_space_for_play(state: &SharedState, incoming_mb: u64) {
    let media_dir = resolve_media_dir(state);
    let Some(short_mb) = disk::host_shortfall_mb(&media_dir, incoming_mb) else {
        return;
    };
    if short_mb == 0 {
        return;
    }
    let active = AppState::load(&state.state_dir)
        .current
        .map(|c| c.title)
        .unwrap_or_default();
    let plan = {
        let (dir, title) = (media_dir.clone(), active);
        tokio::task::spawn_blocking(move || {
            disk::plan_free_space_eviction(
                &dir,
                &title,
                short_mb * 1024 * 1024,
                std::time::Duration::from_secs(EVICT_MIN_AGE_SECS),
            )
        })
        .await
        .unwrap_or_default()
    };
    if plan.is_empty() {
        tracing::warn!(
            "free_space_for_play: {}MB short of floor+{}MB but nothing is evictable",
            short_mb,
            incoming_mb
        );
        return;
    }
    release_and_delete(state, plan, "free_space_for_play").await;
}

/// Delete each planned entry the way that actually frees its space: stop the torrents
/// that hold it open (`delete_files = true`) FIRST, then remove what is left. A bare
/// `remove_file` under librqbit frees nothing until the next restart. A torrent VLC is
/// playing is kept. Every deletion in this file goes through here.
async fn release_and_delete(state: &SharedState, plan: Vec<disk::Eviction>, why: &str) {
    let protected = lock_recover(&state.vlc_torrents).clone();
    for ev in plan {
        let owners = state.torrent_engine.owners_under(&ev.path);
        if owners.iter().any(|id| protected.contains(id)) {
            tracing::info!("{}: keeping {:?}, VLC is playing it", why, ev.path);
            continue;
        }
        tracing::info!(
            "{}: evicting {:?} ({}MB) and releasing {} torrent(s)",
            why,
            ev.path,
            ev.bytes / (1024 * 1024),
            owners.len()
        );
        for id in owners {
            stop_torrent(state, id, true).await;
        }
        disk::delete_entry(&ev.path);
    }
}

/// Age cleanup, plus the 100 GB cap when `enforce_cap`, with each victim's torrent
/// released first. The one entry point for both pruners (2026-11-22: they used to delete
/// under a torrent that held the file open, so the space stayed taken until a restart).
async fn prune_media(state: &SharedState, active_title: &str, enforce_cap: bool) {
    let media_dir = resolve_media_dir(state);
    let title = active_title.to_string();
    let plan = tokio::task::spawn_blocking(move || {
        if enforce_cap {
            disk::plan_cap_prune(&media_dir, &title, disk::MAX_MEDIA_MB)
        } else {
            disk::plan_age_prune(&media_dir, &title)
        }
    })
    .await
    .unwrap_or_default();
    release_and_delete(state, plan, "prune_media").await;
}

/// Start a torrent and return `(torrent_id, http_url)` for `do_play` to wire
/// into `CurrentStream.pid` + ffmpeg's input URL.
/// At most one cap-enforcement prune per this window across ALL torrent-start
/// callers. The Open-in-VLC readiness poll hits `start_torrent_for_play` ~1×/s;
/// this stops the prune's read_dir+du from running every tick.
const PRUNE_DEBOUNCE_SECS: u64 = 60;

async fn start_torrent_for_play(
    state: &SharedState,
    magnet: &str,
    file_index: Option<u32>,
) -> anyhow::Result<(u32, String)> {
    // 2026-08-23: enforce the media-cache cap on EVERY download path here, the
    // single choke point every torrent-start flows through (do_play AND both
    // Open-in-VLC endpoints). Before this, only do_play pruned/checked — so the
    // Open-in-VLC path (the default target) downloaded uncapped and grew the
    // cache to 48 GB (~5× cap) unchecked. Debounced against the ~1 s VLC
    // readiness poll. Runs BEFORE engine.start, so the in-flight file doesn't
    // exist yet and can't be evicted; a later re-prune (>60 s, still
    // downloading) sees it as newest-mtime and recency-protects it. Empty
    // active-title is safe for the same recency reason. See disk::prune_to_fit.
    let should_prune = {
        let mut lp = lock_recover(&state.last_prune);
        let now = Instant::now();
        let due = lp.is_none_or(|t| {
            now.duration_since(t) >= std::time::Duration::from_secs(PRUNE_DEBOUNCE_SECS)
        });
        if due {
            *lp = Some(now);
        }
        due
    };
    if should_prune {
        let media_dir = resolve_media_dir(state);
        prune_media(state, "", true).await;
        // 2026-11-22: make room for the new play instead of refusing it at the host
        // floor. The size is unknown at this choke point, so room for an ordinary pick.
        free_space_for_play(state, disk::DEFAULT_INCOMING_MB).await;
        if let Ok(Some(err)) = disk::check_space(&media_dir) {
            anyhow::bail!(err);
        }
    }

    let info = state.torrent_engine.start(magnet, file_index).await?;
    tracing::info!(
        "librqbit: torrent {} started, file_idx={}, url={}",
        info.id,
        info.file_index,
        info.url
    );
    Ok((info.id, info.url))
}

/// "Is the torrent making progress?" check used by do_play's 12s self-healing
/// fall-through. Returns `true` once librqbit reports any sign of life (peers
/// connected, bytes downloaded, or non-zero speed) before the deadline.
async fn check_torrent_progress(state: &SharedState, torrent_id: u32, timeout_secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        if let Some(p) = state.torrent_engine.progress(torrent_id) {
            if p.bytes_downloaded > 0 || p.peers_connected > 0 || p.speed_bps > 0 {
                tracing::info!(
                    "librqbit: torrent {} progress detected (bytes={}, peers={}, speed={} B/s)",
                    torrent_id,
                    p.bytes_downloaded,
                    p.peers_connected,
                    p.speed_bps
                );
                return true;
            }
        }
    }
    false
}

/// Explicit reliability mode for fresh torrents: wait until librqbit reports
/// the selected file fully downloaded before we switch over to the local-file
/// transcode path.
///
/// Why this is separate from the Local Bypass completion gate: a fresh remote
/// torrent can still suffer source-throughput jitter even if we later wait for
/// ffmpeg to finish the HLS set. "Smooth mode" means eliminate BOTH moving
/// targets: first the torrent, then the HLS manifest.
async fn wait_for_torrent_completion(
    state: &SharedState,
    torrent_id: u32,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let started_at = tokio::time::Instant::now();
    let deadline = started_at + tokio::time::Duration::from_secs(timeout_secs);
    let mut last_bytes = 0_u64;
    let mut last_progress_at = started_at;

    loop {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!(
                "timed out after {}s waiting for torrent download to finish",
                timeout_secs
            );
        }

        let Some(progress) = state.torrent_engine.progress(torrent_id) else {
            anyhow::bail!("torrent disappeared from session before finishing");
        };

        if progress.finished
            || (progress.bytes_total > 0 && progress.bytes_downloaded >= progress.bytes_total)
        {
            tracing::info!(
                "Smooth mode: torrent {} fully downloaded ({} / {} bytes) after {:.1}s",
                torrent_id,
                progress.bytes_downloaded,
                progress.bytes_total,
                started_at.elapsed().as_secs_f64()
            );
            return Ok(());
        }

        if progress.bytes_downloaded > last_bytes {
            last_bytes = progress.bytes_downloaded;
            last_progress_at = tokio::time::Instant::now();
        } else if last_progress_at.elapsed().as_secs() >= 300 {
            anyhow::bail!(
                "torrent download stalled for 300s before finishing ({} / {} bytes)",
                progress.bytes_downloaded,
                progress.bytes_total
            );
        }

        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
    }
}

/// Stop a torrent. `delete_files=true` for failed-start cleanup (sparse
/// placeholders aren't worth keeping); `delete_files=false` for post-playback
/// "keep on disk so Local Bypass can reuse" cleanup.
async fn stop_torrent(state: &SharedState, torrent_id: u32, delete_files: bool) {
    if let Err(e) = state.torrent_engine.stop(torrent_id, delete_files).await {
        tracing::warn!(
            "librqbit: stop({}, {}) failed: {}",
            torrent_id,
            delete_files,
            e
        );
    }
}

/// Source racing (local-only, no debrid — 2026-07-06). Pure gate: race when
/// racing is enabled, the top pick's swarm is weak (`seeds < threshold`), and
/// there are ≥2 candidate releases to race. Weak-gated (not always-on) so the
/// extra concurrent peer connections stay scoped to the slow swarms that need
/// rescuing rather than loading the NIC on every play.
fn should_race_sources(
    enabled: bool,
    selected_seeds: u32,
    seed_threshold: u32,
    candidate_count: usize,
) -> bool {
    enabled && candidate_count >= 2 && selected_seeds < seed_threshold
}

/// Race `candidates` (magnet, file_index) on the shared librqbit session: add
/// them all, poll until one delivers real bytes (or `timeout_secs` elapses),
/// keep the winner, stop + delete the losers. Returns the winner's
/// `(magnet, file_index)` for `do_play` to start via the normal path — that
/// re-`start()` returns `AlreadyManaged`, seamlessly continuing the winner's
/// head-start download. Returns `None` (fall back to the caller's original
/// pick) when nobody delivered bytes before the timeout, so the caller's
/// existing dead-seed check + auto-retry handle a genuinely dead race as today.
async fn race_torrent_sources(
    state: &SharedState,
    candidates: &[(String, Option<u32>)],
    timeout_secs: u64,
) -> Option<(String, Option<u32>)> {
    // librqbit's `add_torrent` on a magnet BLOCKS until metadata resolves —
    // for a dead/obscure swarm that can hang far past our timeout. So each
    // candidate runs in its own task: a stuck metadata fetch on one source
    // never blocks the others (or the deadline). Each task reports its pid the
    // moment `start` returns (`Started`), then polls its own progress and
    // reports the moment it delivers real bytes (`Delivered`). The winner is
    // the first `Delivered`.
    enum RaceMsg {
        Started { idx: usize, pid: u32 },
        Delivered { idx: usize },
        Failed,
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<RaceMsg>(candidates.len() * 2 + 1);
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    for (idx, (magnet, fidx)) in candidates.iter().enumerate() {
        let engine = state.torrent_engine.clone();
        let magnet = magnet.clone();
        let fidx = *fidx;
        let tx = tx.clone();
        tasks.push(tokio::spawn(async move {
            match engine.start(&magnet, fidx).await {
                Ok(info) => {
                    if tx
                        .send(RaceMsg::Started { idx, pid: info.id })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    loop {
                        if let Some(p) = engine.progress(info.id) {
                            if p.bytes_downloaded > 0 {
                                let _ = tx.send(RaceMsg::Delivered { idx }).await;
                                return;
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                }
                Err(e) => {
                    tracing::warn!("race: candidate {} failed to start: {}", idx, e);
                    let _ = tx.send(RaceMsg::Failed).await;
                }
            }
        }));
    }
    drop(tx); // so rx closes once every task has dropped its sender

    let mut started: std::collections::HashMap<usize, u32> = std::collections::HashMap::new();
    let mut failed = 0usize;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let winner_idx: Option<usize> = loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Some(RaceMsg::Started { idx, pid }) => {
                    started.insert(idx, pid);
                }
                Some(RaceMsg::Delivered { idx }) => break Some(idx),
                Some(RaceMsg::Failed) => {
                    failed += 1;
                    if failed >= candidates.len() {
                        tracing::warn!("race: all candidates failed to start");
                        break None;
                    }
                }
                None => break None, // every task ended without delivering
            },
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("race: timed out with no delivery");
                // Fall back to any started source (the caller's dead-seed check
                // then handles a genuinely dead race, as today).
                break started.keys().next().copied();
            }
        }
    };
    // Stop every detector task — the winner already delivered; the losers'
    // poll loops must not run forever.
    for t in &tasks {
        t.abort();
    }
    match winner_idx {
        Some(win) => {
            tracing::info!("race: winner = candidate {}", win);
            // Pause every OTHER started torrent, preserving downloaded episodes
            // in season packs. Disk pruning owns eviction. The winner stays
            // in the session so the caller's re-`start` gets `AlreadyManaged`.
            for (idx, pid) in &started {
                if *idx != win {
                    stop_torrent(state, *pid, false).await;
                }
            }
            let (magnet, fidx) = candidates[win].clone();
            Some((magnet, fidx))
        }
        None => {
            // Nobody won — stop whatever started and let the caller fall back
            // to its original pick (then its 12s dead-seed check errors as today).
            for pid in started.values() {
                stop_torrent(state, *pid, false).await;
            }
            None
        }
    }
}

/// Gate + candidate-gathering wrapper called from `do_play`'s torrent branch
/// (after Local Bypass has already missed). Returns the race winner's
/// `(magnet, file_index)` when a race ran, or `None` to use the caller's
/// original pick (racing disabled, no `result_id`, top pick healthy, or <2
/// candidates). Candidates = the selected result plus the next
/// `race_max_sources − 1` in ranked order (so an explicitly-picked lower
/// result isn't silently upgraded past what the user chose).
async fn maybe_race_sources(
    state: &SharedState,
    req: &PlayRequest,
    search: Option<&crate::search::SearchResult>,
) -> Option<(String, Option<u32>)> {
    if !state.config.race_sources_enabled {
        return None;
    }
    let rid = req.result_id?;
    let search = search?;
    let selected_seeds = search
        .results
        .iter()
        .find(|r| r.id == rid)
        .map(|r| r.seeds)?;
    // Same non-downgrade rule as the VLC racer: a rescue may go sideways or up,
    // never down. See `race_candidate_is_not_a_downgrade`.
    let chosen_title = search
        .results
        .iter()
        .find(|r| r.id == rid)
        .map(|r| r.title.clone())?;
    let candidates: Vec<(String, Option<u32>)> = search
        .results
        .iter()
        .filter(|r| r.id >= rid && !r.magnet.is_empty())
        .filter(|r| crate::search::race_candidate_is_not_a_downgrade(&r.title, &chosen_title))
        // Nor onto a result that plays only by hand, unless the pick is one.
        .filter(|r| {
            !r.plays_only_by_hand()
                || search
                    .results
                    .iter()
                    .any(|c| c.id == rid && c.plays_only_by_hand())
        })
        .take(state.config.race_max_sources)
        .map(|r| (r.magnet.clone(), r.file_index))
        .collect();
    if !should_race_sources(
        true,
        selected_seeds,
        state.config.race_seed_threshold,
        candidates.len(),
    ) {
        return None;
    }
    tracing::info!(
        "race: top pick has {} seeds (< {}), racing {} sources",
        selected_seeds,
        state.config.race_seed_threshold,
        candidates.len()
    );
    race_torrent_sources(state, &candidates, state.config.race_timeout_secs).await
}

/// How long a chosen source is given before a race may switch away from it.
///
/// Shorter than the stall gate (`vlc_stall_gate_secs`), so a race still gets to
/// rescue a source before it is condemned outright, and long enough that an
/// ordinary cold start is not mistaken for a failure.
const RACE_GRACE_SECS: u64 = 8;

/// May a race take the viewer OFF the source they chose?
///
/// The old condition was `bytes == 0`, evaluated on the first readiness poll about
/// a second and a half in — at which point a perfectly healthy swarm has also
/// delivered zero bytes, because a cold start routinely takes ten to fifteen
/// seconds. So the race fired on essentially every thin-swarm pick and switched on
/// whichever alternative happened to move first, which is a PREDICTION about
/// delivery standing in for a measurement of it: the same mistake as the
/// seed-viability bar, one layer down.
///
/// The condition is now the stall gate's, on a shorter clock: bytes AND peers AND
/// speed all zero. Peers matter because day-one swarm poisoning fills connection
/// slots with decoys that handshake and send nothing — such a source sits at zero
/// bytes for a while and then breaks through, and it has PEERS throughout, so
/// gating on bytes alone would race away from exactly what it should wait for.
///
/// Anchor 2026-09-06, The Diplomat S03E07: the chosen 5.64 GB 2160p was moving at
/// a few kilobytes a second when the race fired at four seconds and handed the
/// episode to a 2.41 GB 1080p.
pub fn race_switch_is_warranted(
    bytes: u64,
    peers: usize,
    speed_bps: u64,
    elapsed_secs: u64,
) -> bool {
    elapsed_secs >= RACE_GRACE_SECS && bytes == 0 && peers == 0 && speed_bps == 0
}

/// Should the VLC path give up on a source that resolved but is delivering nothing?
///
/// Pure so the POLICY can be tested without a live swarm. The condition mirrors
/// `check_torrent_progress` deliberately rather than being re-derived: a source is dead
/// only when bytes AND peers AND speed are all zero. Day-one swarm poisoning fills
/// connection slots with decoys that handshake but never send, so a poisoned source sits
/// at zero bytes for ~30s and then breaks through — it has PEERS the whole time, so it
/// must survive. Gating on bytes alone would kill exactly what f30fdca taught us to wait
/// for.
pub fn vlc_source_is_stalled(
    bytes: u64,
    peers: usize,
    speed_bps: u64,
    elapsed_secs: u64,
    total_bytes: u64,
    initializing: bool,
) -> bool {
    // A torrent still INITIALIZING (hashing existing data, resolving) legitimately has
    // no bytes, no peers and no speed — it has not started trying yet. Condemning it
    // would be the same false positive as judging a poisoned swarm on bytes alone, just
    // one phase earlier. librqbit already reports the phase; it was simply unread.
    if initializing {
        return false;
    }
    let gate = vlc_stall_gate_secs(total_bytes);
    bytes == 0 && peers == 0 && speed_bps == 0 && elapsed_secs >= gate
}

/// Record a readiness poll and return when the clock started and how many bytes
/// have arrived since.
///
/// Both gates above take bytes DELIVERED, never bytes present: librqbit's
/// progress_bytes counts everything the torrent has, so a torrent resumed from disk
/// starts with bytes > 0 and was never judged dead however long it sat with no peers
/// (Search Party S03E10, 2026-11-03: 508 MB on disk, zero peers for four minutes).
/// The clock and the baseline start when hashing ends, because progress_bytes climbs
/// while existing data is verified and a baseline taken then would read the end of
/// hashing as a delivery.
pub fn mark_vlc_first_poll(
    polls: &mut HashMap<u32, (Instant, u64)>,
    tid: u32,
    bytes: u64,
    initializing: bool,
    now: Instant,
) -> (Instant, u64) {
    if initializing {
        polls.remove(&tid);
        return (now, 0);
    }
    let (first, baseline) = *polls.entry(tid).or_insert((now, bytes));
    (first, bytes.saturating_sub(baseline))
}

/// 12s normally, 30s for a large source — the same split do_play uses, because a big
/// release legitimately takes longer to get its first pieces moving.
fn vlc_opening_ready(
    finished: bool,
    ends_present: bool,
    opening_complete: bool,
    early_opening: bool,
) -> bool {
    finished || (ends_present && (opening_complete || early_opening))
}

#[derive(Debug)]
pub struct BufferProgress {
    high_water: u64,
    downloaded_high_water: u64,
    /// What had arrived at each poll of the last few seconds.
    arrivals: std::collections::VecDeque<(Instant, u64)>,
    advanced_at: Instant,
    polled_at: Instant,
    logged: Option<(u64, bool)>,
}
impl BufferProgress {
    /// True when the opening or the file's end has moved since the last line logged about
    /// them. A piece held by a slow peer then shows as a long gap between two lines.
    fn worth_logging(&mut self, opening: u64, ends: bool) -> bool {
        self.logged.replace((opening, ends)) != Some((opening, ends))
    }
    fn new(bytes: u64, downloaded: u64, now: Instant) -> Self {
        Self {
            high_water: bytes,
            downloaded_high_water: downloaded,
            arrivals: Default::default(),
            advanced_at: now,
            polled_at: now,
            logged: None,
        }
    }
    fn stalled(&mut self, bytes: u64, downloaded: u64, initializing: bool, now: Instant) -> bool {
        // Cached bytes establish a baseline, not evidence of current delivery.
        // New pieces anywhere count: rarest-first downloads need not extend the
        // opening prefix on every poll. Readiness still requires that prefix.
        if initializing || now.duration_since(self.polled_at).as_secs() > 15 {
            *self = Self::new(bytes, downloaded, now);
        } else if bytes > self.high_water || downloaded > self.downloaded_high_water {
            self.high_water = self.high_water.max(bytes);
            self.downloaded_high_water = self.downloaded_high_water.max(downloaded);
            self.advanced_at = now;
        }
        self.polled_at = now;
        now.duration_since(self.advanced_at).as_secs() >= 90
    }
    /// Bytes per second that arrived over at least the last `secs`, or None before this wait
    /// has lasted that long. What was on disk already is never a delivery.
    fn delivery(&self, secs: f64, now: Instant) -> Option<f64> {
        let (last, end) = *self.arrivals.back()?;
        let (from, start) = *self
            .arrivals
            .iter()
            .rev()
            .find(|(at, _)| now.duration_since(*at).as_secs_f64() >= secs)?;
        let took = last.duration_since(from).as_secs_f64();
        (took > 0.0).then(|| end.saturating_sub(start) as f64 / took)
    }
    /// `fetched` is `TorrentProgress::bytes_fetched`; it starts over when a torrent is resumed.
    fn record_arrival(&mut self, fetched: u64, now: Instant) {
        if self
            .arrivals
            .back()
            .is_some_and(|(_, last)| fetched < *last)
        {
            self.arrivals.clear();
        }
        self.arrivals.push_back((now, fetched));
        while self.arrivals.len() > 2
            && now.duration_since(self.arrivals[1].0) >= std::time::Duration::from_secs(8)
        {
            self.arrivals.pop_front();
        }
    }
    /// May VLC open before the whole opening is here? Only on measured delivery, and the
    /// faster it is, the less has to be here first (`EARLY_OPENINGS`).
    fn early_opening(&self, opening: u64, bitrate: u64, now: Instant) -> bool {
        let video = bitrate as f64 / 8.0;
        bitrate > 0
            && EARLY_OPENINGS.iter().any(|e| {
                opening as f64 >= (e.video_secs * video).max(e.at_least as f64)
                    // Over the whole time asked for, and still so in its last moments: a source
                    // that has just stopped keeps a fine average for seconds.
                    && [e.measured_secs, NOW_SECS].iter().all(|secs| {
                        self.delivery(*secs, now)
                            .is_some_and(|rate| rate >= e.times_bitrate * video)
                    })
            })
    }
}

/// How far back "right now" reaches when a delivery is measured.
const NOW_SECS: f64 = 1.5;

/// One way for VLC to open early: the video arrives at `times_bitrate` its own bitrate over
/// `measured_secs`, and `video_secs` of it (and `at_least` bytes) are here from the start.
struct EarlyOpening {
    measured_secs: f64,
    times_bitrate: f64,
    video_secs: f64,
    at_least: u64,
}
/// Replayed on 12 recorded starts (2026-12-30): these opened 2 to 8 s sooner than the last
/// row alone, and none ran dry in the half minute that was recorded. VLC takes about 2 s to
/// start and buffers 3 s itself, which is why 3 s of video is the floor.
const EARLY_OPENINGS: [EarlyOpening; 3] = [
    EarlyOpening {
        measured_secs: NOW_SECS,
        times_bitrate: 2.0,
        video_secs: 3.0,
        at_least: 4 * 1024 * 1024,
    },
    EarlyOpening {
        measured_secs: 3.0,
        times_bitrate: 1.5,
        video_secs: 8.0,
        at_least: 8 * 1024 * 1024,
    },
    EarlyOpening {
        measured_secs: 6.0,
        times_bitrate: 1.2,
        video_secs: 20.0,
        at_least: 16 * 1024 * 1024,
    },
];

pub fn vlc_stall_gate_secs(total_bytes: u64) -> u64 {
    if total_bytes > 8_000_000_000 {
        30
    } else {
        12
    }
}

/// Whether this release may race: it has not in the last ten minutes. The longest wait for a
/// source is fifteen, so a wait has one race, two at the most.
fn first_race(raced: &mut HashMap<String, Instant>, magnet: &str, now: Instant) -> bool {
    raced.retain(|_, at| now.duration_since(*at) < std::time::Duration::from_secs(600));
    raced.insert(magnet.to_string(), now).is_none()
}

/// The VLC-path twin of `maybe_race_sources`.
///
/// Same gate, same tested racer, different return type: the Chromecast path hands
/// `do_play` a (magnet, file_index) to start, whereas the VLC path addresses sources by
/// RESULT ID, so this maps the winner back to its id for the remote to switch to.
///
/// Racing earns its keep because a seed count is a CLAIM, not deliverable capacity:
/// the race is the empirical delivery test that a tracker scrape only approximates.
///
/// ⚠ CORRECTED 2026-09-04. This comment used to justify itself with "Torrentio
/// periodically returns `seeders: null` for every result". That never happened.
/// `TorrentResult.seeds` is a `u32` serialised as **`seeds`**, so a null is not
/// representable; every observation of it came from a diagnostic that read a
/// `seeders` key which has never existed, and `.get()` duly returned None.
/// Measured against the live API the same day: Silo S03E10 came back 3024 / 1844 /
/// 919 seeds, and the counts sit in Torrentio's `title` text as `👤 <n>`, parsed
/// correctly by `parse_torrentio_title` throughout. The ranker is not blind.
async fn maybe_race_sources_for_vlc(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
) -> Option<usize> {
    if !state.config.race_sources_enabled {
        return None;
    }
    // The list this play was chosen from, not whatever was searched for since.
    let search = vlc_search(state, pin)?;
    let magnet = search
        .results
        .iter()
        .find(|r| r.id == rid)
        .map(|r| r.magnet.clone())?;
    // One race per source and wait. The readiness endpoint is polled every ~1.5s and a race
    // started on every tick would be a stampede, not a rescue. By the release, not by its place
    // in a list: kept by place, the first film whose top result raced ended every later race.
    if !first_race(&mut lock_recover(&state.vlc_raced), &magnet, Instant::now()) {
        return None;
    }
    let selected_seeds = search
        .results
        .iter()
        .find(|r| r.id == rid)
        .map(|r| r.seeds)?;
    // Only sources that are NOT a picture downgrade may be raced — see
    // `race_candidate_is_not_a_downgrade`. Without this the race silently undoes
    // the ranker's quality decision, because a smaller file with a fuller swarm
    // wins a delivery test almost every time.
    let chosen_title = search
        .results
        .iter()
        .find(|r| r.id == rid)
        .map(|r| r.title.clone())?;
    let candidates: Vec<(String, Option<u32>)> = search
        .results
        .iter()
        .filter(|r| r.id >= rid && !r.magnet.is_empty())
        .filter(|r| crate::search::race_candidate_is_not_a_downgrade(&r.title, &chosen_title))
        // Nor onto a result that plays only by hand, unless the pick is one.
        .filter(|r| {
            !r.plays_only_by_hand()
                || search
                    .results
                    .iter()
                    .any(|c| c.id == rid && c.plays_only_by_hand())
        })
        .take(state.config.race_max_sources)
        .map(|r| (r.magnet.clone(), r.file_index))
        .collect();
    if !should_race_sources(
        true,
        selected_seeds,
        state.config.race_seed_threshold,
        candidates.len(),
    ) {
        return None;
    }
    tracing::info!(
        "race (vlc): result #{} has {} seeds (< {}), racing {} sources",
        rid,
        selected_seeds,
        state.config.race_seed_threshold,
        candidates.len()
    );
    let (winner_magnet, _) =
        race_torrent_sources(state, &candidates, state.config.race_timeout_secs).await?;
    let winner_id = search
        .results
        .iter()
        .find(|r| r.magnet == winner_magnet)
        .map(|r| r.id)?;
    if winner_id != rid {
        tracing::info!(
            "race (vlc): result #{} won, switching from #{}",
            winner_id,
            rid
        );
    }
    Some(winner_id)
}

/// How long a pick may wait for its first piece before an equally good release is started
/// beside it. With peers that deliver, half the first pieces came within 1 s of the start.
const RIVAL_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
/// When neither the pick nor the first rival has sent anything for this long, one more equal
/// is started. On 30 December two silent releases of an episode cost 27 s while others stood by.
const NEXT_RIVAL_AFTER: std::time::Duration = std::time::Duration::from_secs(4);
const MAX_RIVALS: usize = 2;
/// A rival nobody has asked about for this long is stopped: the wait it served is over.
const RIVAL_UNATTENDED: std::time::Duration = std::time::Duration::from_secs(10);

/// A result's id, magnet and file index: what it takes to start it.
type Release = (usize, String, Option<u32>);

/// Releases started beside a slow pick (hedged requests, as in "The Tail at Scale").
#[derive(Clone)]
pub struct Rivals {
    /// Empty: there is no equal, or this wait is itself the result of a switch.
    releases: Vec<Release>,
    newest: Instant,
    asked: Instant,
}

impl Rivals {
    fn new(releases: Vec<Release>) -> Self {
        let now = Instant::now();
        Self {
            releases,
            newest: now,
            asked: now,
        }
    }
}

/// The results an unlucky pick may be traded for, best seeded first: its equals
/// (`search::is_an_equal_release`), never one ranked above the pick, which was passed over.
fn rivals_for(
    results: &[crate::search::TorrentResult],
    id: usize,
) -> Vec<&crate::search::TorrentResult> {
    let Some(pick) = results.iter().find(|r| r.id == id) else {
        return Vec::new();
    };
    let mut equals: Vec<_> = results
        .iter()
        .filter(|r| r.id > id && !r.magnet.is_empty() && r.info_hash != pick.info_hash)
        .filter(|r| crate::search::is_an_equal_release(r, pick))
        .collect();
    equals.sort_by_key(|r| (std::cmp::Reverse(r.seeds), r.id));
    // Two files of one torrent share its peers, so the second would add nothing.
    let mut seen = std::collections::HashSet::new();
    equals.retain(|r| seen.insert(r.info_hash.clone()));
    equals
}

/// The next release to start beside a silent pick, if it is time for one.
fn next_rival(
    results: &[crate::search::TorrentResult],
    id: usize,
    running: &[Release],
    since_newest: std::time::Duration,
    anything_arrived: bool,
) -> Option<Release> {
    let due = match running.len() {
        0 => true, // the caller has waited RIVAL_AFTER
        n => n < MAX_RIVALS && since_newest >= NEXT_RIVAL_AFTER && !anything_arrived,
    };
    due.then(|| {
        rivals_for(results, id)
            .into_iter()
            .find(|r| running.iter().all(|(_, m, _)| *m != r.magnet))
            .map(|r| (r.id, r.magnet.clone(), r.file_index))
    })?
}

/// Whether a release that was started has sent anything over the network.
fn has_sent_something(state: &SharedState, release: &Release) -> bool {
    started_torrent(state, &release.1)
        .and_then(|tid| state.torrent_engine.progress(tid))
        .is_some_and(|p| p.bytes_fetched > 0 || p.finished)
}

fn rivals_of(state: &SharedState, id: usize, pin: VlcPin<'_>) -> Vec<Release> {
    if lock_recover(&state.vlc_rivals).is_empty() {
        return Vec::new();
    }
    magnet_of(state, id, pin)
        .and_then(|pick| {
            lock_recover(&state.vlc_rivals)
                .get(&pick)
                .map(|r| r.releases.clone())
        })
        .unwrap_or_default()
}

fn has_rivals(state: &SharedState, id: usize, pin: VlcPin<'_>) -> bool {
    !rivals_of(state, id, pin).is_empty()
}

/// Whether one of the releases beside this pick is delivering.
fn a_rival_delivers(state: &SharedState, id: usize, pin: VlcPin<'_>) -> bool {
    rivals_of(state, id, pin)
        .iter()
        .any(|r| has_sent_something(state, r))
}

/// The result to move this wait to, once its rival can be opened while the pick cannot.
///
/// The race above fires only for a pick with no bytes, no peers and no speed: the switch it
/// made on a seed count, or on whoever moved first, once traded a good picture for a starved
/// one (2026-09-06). This one runs both and compares what has arrived, and only between
/// releases of the same picture.
async fn rival_that_opens_first(
    state: &SharedState,
    id: usize,
    pin: VlcPin<'_>,
    opening: u64,
    waited: std::time::Duration,
) -> Option<usize> {
    if !state.config.race_sources_enabled {
        return None;
    }
    let pick = magnet_of(state, id, pin)?;
    let known = {
        let mut rivals = lock_recover(&state.vlc_rivals);
        rivals.get_mut(&pick).map(|r| {
            r.asked = Instant::now();
            r.clone()
        })
    };
    let first = known.is_none();
    if first && (waited < RIVAL_AFTER || opening > 0) {
        return None;
    }
    let mut rivals = known.unwrap_or_else(|| Rivals::new(Vec::new()));
    // Empty and known: no equal, or a wait that has been moved already.
    if first || !rivals.releases.is_empty() {
        let arrived = opening > 0 || rivals.releases.iter().any(|r| has_sent_something(state, r));
        let search = vlc_search(state, pin)?;
        let since = rivals.newest.elapsed();
        if let Some(next) = next_rival(&search.results, id, &rivals.releases, since, arrived) {
            tracing::info!(
                "vlc: result #{id} has nothing of its opening after {}s, starting result #{} beside it",
                waited.as_secs(),
                next.0
            );
            rivals.releases.push(next);
            rivals.newest = Instant::now();
        }
        lock_recover(&state.vlc_rivals).insert(pick.clone(), rivals.clone());
        if first && !rivals.releases.is_empty() {
            tokio::spawn(stop_unattended_rivals(state.clone(), pick.clone()));
        }
    }
    let mut winner = None;
    for release in &rivals.releases {
        if let Some((tid, have)) = opens(state, release).await {
            winner = Some((release.clone(), tid, have));
            break;
        }
    }
    let ((rid, magnet, _), rtid, have) = winner?;
    tracing::info!(
        "vlc: result #{rid} has {} MiB of its opening, result #{id} has {}: switching",
        have / 1048576,
        opening / 1048576
    );
    {
        let mut all = lock_recover(&state.vlc_rivals);
        all.remove(&pick);
        all.insert(magnet.clone(), Rivals::new(Vec::new()));
    }
    let losers = rivals.releases.into_iter().map(|(_, m, _)| m);
    for loser in losers.filter(|m| *m != magnet).chain([pick]) {
        tokio::spawn(stop_once_started(state.clone(), loser, rtid));
    }
    Some(rid)
}

/// Whether VLC could open this release now: its torrent and how much of its opening is here.
async fn opens(state: &SharedState, release: &Release) -> Option<(u32, u64)> {
    let (_, magnet, rfi) = release;
    let rfi = *rfi;
    let StartState::Ready(rtid) = begin_or_poll_start(state, magnet, rfi) else {
        return None;
    };
    let rfi = rfi.unwrap_or(0);
    let engine = &state.torrent_engine;
    engine.hold_opening(rtid, rfi as usize);
    let (have, target) = engine.startup_buffer(rtid, rfi as usize);
    let file = engine
        .file_relative_path(rtid, rfi as usize)
        .map(|rel| resolve_media_dir(state).join(rel));
    let bitrate = match &file {
        Some(f) if have > 0 => media_quality_now(state, f).await.map(|q| q.bitrate_bps),
        _ => None,
    };
    let ends = have > 0 && engine.ends_present(rtid, rfi as usize);
    // Its delivery is measured from now on, by the same rules as the pick's, so that a winner
    // has nothing left to prove. Its own bytes only, and none while its files are checked.
    let p = engine.progress(rtid)?;
    let early = {
        let now = Instant::now();
        let checking = p.state == crate::torrent_engine::TorrentState::Initializing;
        let mut progress = lock_recover(&state.vlc_buffer_progress);
        let sample = progress
            .entry((rtid, rfi))
            .or_insert_with(|| BufferProgress::new(have, p.bytes_downloaded, now));
        sample.stalled(have, p.bytes_downloaded, checking, now);
        if !checking {
            sample.record_arrival(p.bytes_fetched, now);
        }
        !checking && sample.early_opening(have, bitrate.unwrap_or(0), now)
    };
    // It wins by being openable, never by being ahead: 8 MB from one slow peer once took the
    // wait away from a source that had only just been found (2026-12-30).
    vlc_opening_ready(false, ends, target > 0 && have >= target, early).then_some((rtid, have))
}

/// The answer that moves the wait to another result; the remote follows it.
fn better_source(id: usize) -> Json<Value> {
    Json(json!({
        "ready": false, "pct": 0, "switch_to": id, "phase": "better source found",
    }))
}

fn magnet_of(state: &SharedState, id: usize, pin: VlcPin<'_>) -> Option<String> {
    let search = vlc_search(state, pin)?;
    let pick = search.results.into_iter().find(|r| r.id == id)?;
    (!pick.magnet.is_empty()).then_some(pick.magnet)
}

/// The pick opened: stop what ran beside it. Its bytes stay on disk.
fn drop_rival(state: &SharedState, id: usize, pin: VlcPin<'_>) {
    if lock_recover(&state.vlc_rivals).is_empty() {
        return;
    }
    if let Some(pick) = magnet_of(state, id, pin) {
        drop_rival_of(state, &pick);
    }
}

fn drop_rival_of(state: &SharedState, pick: &str) {
    let dropped = lock_recover(&state.vlc_rivals).remove(pick);
    let keep = started_torrent(state, pick).unwrap_or(0);
    for (_, magnet, _) in dropped.map(|r| r.releases).unwrap_or_default() {
        tokio::spawn(stop_once_started(state.clone(), magnet, keep));
    }
}

/// The torrent a magnet was started as, if that has been answered.
fn started_torrent(state: &SharedState, magnet: &str) -> Option<u32> {
    let cell = lock_recover(&state.starts).get(magnet)?.0.clone();
    let started = lock_recover(&cell).clone();
    match started {
        StartState::Ready(tid) => Some(tid),
        _ => None,
    }
}

/// Stop the torrent of a release that lost, also when its start is still being answered. Ends
/// with that start, which METADATA_TIMEOUT bounds. `keep` is the one the wait goes on with.
async fn stop_once_started(state: SharedState, magnet: String, keep: u32) {
    loop {
        let cell = lock_recover(&state.starts)
            .get(&magnet)
            .map(|(cell, _)| cell.clone());
        let started = cell.map(|c| lock_recover(&c).clone());
        match started {
            Some(StartState::Ready(tid)) => {
                let wanted = tid == keep || lock_recover(&state.vlc_torrents).contains(&tid);
                if !wanted {
                    stop_torrent(&state, tid, false).await;
                }
                return;
            }
            Some(StartState::InFlight) => {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Some(StartState::Failed(_)) | None => return,
        }
    }
}

/// Ends with the wait: when the rival was dropped or won, or `RIVAL_UNATTENDED` after the last
/// poll, which is how a cancelled wait looks from here.
async fn stop_unattended_rivals(state: SharedState, pick: String) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let asked = lock_recover(&state.vlc_rivals).get(&pick).map(|r| r.asked);
        match asked {
            None => return,
            Some(at) if at.elapsed() > RIVAL_UNATTENDED => {
                tracing::info!("vlc: nobody waits any more, stopping what ran beside the pick");
                return drop_rival_of(&state, &pick);
            }
            Some(_) => {}
        }
    }
}

/// "Is the torrent worker still alive?" check used by the post-playback
/// reaper. `pid == 0` is Local Bypass (no torrent worker); the reaper then
/// relies entirely on ffmpeg liveness.
fn is_torrent_alive(state: &SharedState, torrent_id: u32) -> bool {
    if torrent_id == 0 {
        return true;
    }
    state.torrent_engine.handle(torrent_id).is_some()
}

/// axum handler for the librqbit streaming endpoint.
/// `GET /torrent/{id}/stream/{file_idx}` — thin wrapper around the
/// pure HTTP-response builder unit-tested in `torrent_stream.rs`.
async fn handle_torrent_stream(
    State(state): State<SharedState>,
    axum::extract::Path((id, file_idx)): axum::extract::Path<(u32, usize)>,
    headers: HeaderMap,
) -> axum::response::Response {
    match torrent_stream::serve_torrent_stream(&state.torrent_engine, id, file_idx, &headers).await
    {
        Ok(resp) => resp,
        Err(status) => status.into_response(),
    }
}

// --- Request types ---

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    /// `movie=1` forces movie, `movie=0` means explicitly NOT a movie.
    movie: Option<String>,
    /// `tv=1` forces TV. Without this the web remote's TV toggle was indistinguishable
    /// from saying nothing, so the server auto-detected and could return a film.
    tv: Option<String>,
    season: Option<u32>,
    episode: Option<u32>,
    /// Play target the web remote currently has selected (chromecast / vlc / phone
    /// / shannon). Only "chromecast" keeps the tier-4 H.264 preference; native-HEVC
    /// targets re-rank by seed count so a well-seeded HEVC isn't demoted.
    target: Option<String>,
    /// `pref=auto|uhd|hd|saver` — what the viewer asked for, from the quality
    /// control in the remote. Absent means Auto, EXCEPT off-LAN where it means
    /// Saver. Supersedes `frugal=1`, which is still accepted.
    pref: Option<String>,
    /// The download speed the page measured from here (`/speedtest`), sent by a
    /// computer away from home so that unasked does not have to mean Saver.
    mbps: Option<f64>,
    /// `frugal=1` — bandwidth costs money right now (a phone on mobile data, a
    /// laptop on a hotspot). Caps at 1080p and picks the SMALLEST encode rather
    /// than the largest, taking an episode from roughly 12 GB to roughly 1 GB.
    /// Set by shift-clicking a play button. See `RankOpts::frugal`.
    frugal: Option<String>,
}

#[derive(Deserialize)]
pub struct PlayRequest {
    pub magnet: Option<String>,
    /// Play search result by ID (1-8) from last search — auto-fills magnet, file_index, metadata
    pub result_id: Option<usize>,
    pub target: Option<String>,
    pub cast_name: Option<String>,
    pub title: Option<String>,
    pub file_index: Option<u32>,
    pub no_subs: Option<bool>,
    pub no_intro: Option<bool>,
    pub smooth: Option<bool>,
    pub subtitle_lang: Option<String>,
    pub imdb_id: Option<String>,
    pub show: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub seek_to: Option<f64>,
    pub duration: Option<f64>,
    pub quality: Option<String>,
    pub size: Option<String>,
    /// Apr 28, 2026 (Apr 29 corrected): TMDB poster URL for the playing
    /// item. Auto-filled by the play handler from `last_search.json`'s
    /// `show.poster_url`. Sent through to `cast_url`'s `CastMetadata` so
    /// the Default Media Receiver shows a poster + title splash on top of
    /// the playback view. Does NOT affect progress-bar overlay behavior —
    /// that is governed by stream type (live vs VOD HLS). See spela
    /// CLAUDE.md § "DMR overlay is stream-type-dependent".
    pub poster_url: Option<String>,
    /// 2026-10-04: play this search result even though it is MARKED (a cam copy,
    /// or a release of a different film). Sent by the remote only for a tap on a
    /// row marked as one. See `refusal_for_marked`.
    #[serde(default, alias = "allow_cam")]
    pub allow_marked: Option<bool>,
    /// Set by a viewer that cannot show separate subtitles (the TV app): burn
    /// them into the picture even where the video would otherwise be copied.
    pub burn_subs: Option<bool>,
}

#[derive(Deserialize)]
struct SeekRequest {
    t: Option<f64>,
    seconds: Option<f64>,
}

#[derive(Deserialize)]
struct VolumeRequest {
    level: Option<u32>,
}

#[derive(Deserialize)]
struct CastInfoRequest {
    device: Option<String>,
}

// --- Handlers ---

/// The share of a measured link a stream may need: the rest absorbs the dips of
/// a mobile uplink and a VPN.
const LINK_SHARE: f64 = 0.7;
/// Below this a measured link is treated as not worth it: Saver.
const MIN_LINK_MBPS: f64 = 8.0;
const SPEEDTEST_BYTES: usize = 6_000_000;

/// A report older than this is forgotten: the machine may have changed networks
/// or gone to sleep without saying so.
const METERED_TTL: std::time::Duration = std::time::Duration::from_secs(180);

/// Has this address lately said that it is on a connection that costs money?
fn is_metered(state: &ServerState, client: std::net::IpAddr) -> bool {
    state
        .metered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&client)
        .is_some_and(|at| at.elapsed() < METERED_TTL)
}

#[derive(serde::Deserialize)]
struct LinkReport {
    metered: bool,
}

/// A program on the viewing computer knows what the browser cannot: that the
/// network under it is a phone's hotspot.
async fn handle_link(
    State(state): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    Json(report): Json<LinkReport>,
) -> Json<Value> {
    let client = effective_client_ip(peer.ip(), last_forwarded_for(&headers));
    let mut metered = state.metered.lock().unwrap_or_else(|e| e.into_inner());
    metered.retain(|_, at| at.elapsed() < METERED_TTL);
    if report.metered {
        metered.insert(client, Instant::now());
    } else {
        metered.remove(&client);
    }
    Json(json!({"ok": true}))
}

/// Bytes to time a download against. Nothing for a client on the home network,
/// whose link needs no measuring.
async fn handle_speedtest(
    State(state): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let client = effective_client_ip(peer.ip(), last_forwarded_for(&headers));
    if !client_is_off_lan(client) || is_metered(&state, client) {
        return StatusCode::NO_CONTENT.into_response();
    }
    // Noise, so that nothing on the way can compress it and flatter the link.
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    let body: Vec<u8> = (0..SPEEDTEST_BYTES)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    ([(header::CACHE_CONTROL, "no-store")], body).into_response()
}

async fn handle_search(
    State(state): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    Query(params): Query<SearchParams>,
) -> Json<Value> {
    // Where is this client, and might it be paying by the megabyte? See
    // `client_is_off_lan` for why the source address beats anything the browser
    // can tell us, and for the imprecision that is deliberately accepted.
    let client = effective_client_ip(peer.ip(), last_forwarded_for(&headers));
    let off_lan = client_is_off_lan(client);
    let q = match params.q {
        Some(q) if !q.is_empty() => q,
        _ => return Json(json!({"error": "Missing q parameter"})),
    };
    let kind = crate::search::parse_media_kind(params.movie.as_deref(), params.tv.as_deref());
    match state
        .search_engine
        .search(&q, kind, params.season, params.episode)
        .await
    {
        Ok(mut result) => {
            // 2026-07-28: the ranker prefers H.264 because NVENC-transcoding targets
            // (chromecast + renderer, which pull server NVENC H.264) insta-play it. For
            // native-HEVC-decode targets (vlc + phone/browser) re-rank WITHOUT that
            // preference, so a well-seeded HEVC isn't demoted below a starved H.264.
            // (Re-ranking reassigns result ids, so it must precede the partial-download
            // enrichment + save_last_search below.) Axis = needs-H.264-transcode, not
            // the literal "chromecast".
            // What the viewer asked for, if anything. `frugal=1` stays accepted as
            // the older spelling. When nothing is asked and the client reached us
            // from OUTSIDE the home LAN, the default becomes Saver: spela is
            // LAN-only, so WireGuard is the only way in from mobile data or a
            // hotspot, and a wrong guess there costs money rather than pixels.
            let asked = params.pref.as_deref().or(params.frugal.as_deref().map(|f| {
                if f == "1" {
                    "saver"
                } else {
                    "auto"
                }
            }));
            // A computer that measured its link may have what the link carries.
            // Only where the picture comes to that device, and only when the
            // runtime is known, since a size says nothing about speed without it.
            let runtime = result.show.as_ref().and_then(|sh| sh.runtime_min);
            let to_this_device = params
                .target
                .as_deref()
                .is_some_and(|t| matches!(t, "vlc" | "phone"));
            let link = params
                .mbps
                .filter(|m| {
                    off_lan
                        && !is_metered(&state, client)
                        && asked.is_none()
                        && to_this_device
                        && m.is_finite()
                        && *m >= MIN_LINK_MBPS
                })
                .zip(runtime);
            let pref = match asked {
                Some(a) => crate::search::QualityPref::from_param(Some(a)),
                None if off_lan && link.is_none() => crate::search::QualityPref::Saver,
                None => crate::search::QualityPref::Auto,
            };
            // Releases whose served bytes once read as Dolby Vision profile 5 are
            // marked before the ranking below: the name cannot tell profile 5 from 8
            // (2026-11-09, `record_dolby_vision_p5`), and the ranker ORs the mark in.
            mark_known_dolby_vision_p5(&state, &mut result.results);
            // A non-Auto preference re-ranks whatever the target is: a Chromecast on
            // a hotspot costs exactly as much per gigabyte as a phone does.
            if pref != crate::search::QualityPref::Auto
                && !params
                    .target
                    .as_deref()
                    .is_some_and(|t| matches!(t, "vlc" | "phone"))
            {
                let orig_lang = result
                    .show
                    .as_ref()
                    .and_then(|sh| sh.original_language.clone());
                let runtime_min = result.show.as_ref().and_then(|sh| sh.runtime_min);
                crate::search::rank_results_mut_opts(
                    &mut result.results,
                    crate::search::RankOpts {
                        transcoding: true,
                        original_language: orig_lang.as_deref(),
                        pref,
                        runtime_min,
                    },
                );
            }
            if params
                .target
                .as_deref()
                .is_some_and(|t| matches!(t, "vlc" | "phone"))
            {
                let orig_lang = result
                    .show
                    .as_ref()
                    .and_then(|sh| sh.original_language.clone());
                let runtime_min = result.show.as_ref().and_then(|sh| sh.runtime_min);
                crate::search::rank_results_mut_opts(
                    &mut result.results,
                    crate::search::RankOpts {
                        transcoding: false,
                        original_language: orig_lang.as_deref(),
                        pref,
                        runtime_min,
                    },
                );
            }
            if let Some((mbps, runtime)) = link {
                crate::search::demote_heavier_than(&mut result.results, mbps * LINK_SHARE, runtime);
            }
            // The cut comes last, after every ranking above has had the whole
            // list to choose from (see `truncate_ranked`).
            crate::search::truncate_ranked(&mut result.results);
            // 2026-06-30: enrich each result with its on-disk partial-download
            // % so the web remote can tint already-(part-)downloaded sources
            // green — tapping one resumes (librqbit overwrite:true) instead of
            // re-downloading. Scan media_dir only (the torrent cache); a
            // complete copy in a library_dir would already be Local-Bypassed.
            let media_dir = resolve_media_dir(&state);
            for r in result.results.iter_mut() {
                r.partial_pct = result_partial_pct(&media_dir, r);
            }
            // Save results so `play <N>` can reference them
            AppState::save_last_search(&state.state_dir, &result);
            if params.target.is_some() {
                look_up_likely_plays(&state, &result.results);
            }
            let mut body =
                serde_json::to_value(result).unwrap_or(json!({"error": "serialize failed"}));
            // Off the home network an unasked search means Saver; the page has
            // to be able to show that instead of claiming Auto.
            body["pref"] = json!(pref.wire());
            Json(body)
        }
        Err(e) => {
            // 2026-05-25: clear last_search.json on search ERROR so a
            // follow-up `/play N` returns a clean "Result #N not found in
            // last search" error instead of replaying STALE prior-search
            // results from a different query.
            //
            // Anchoring incident: 2026-05-24 evening — Fredrik pressed A
            // on "Ex Machina" in the kiosk WatchSubmenu. Kiosk
            // dispatched the title to spela-local, which called /search
            // then /play 1. The /search hit a transient error (network
            // blip / TMDB / Torrentio timeout) and returned 4xx without
            // updating last_search.json. The stale last_search from a
            // PRIOR session held "The Boys S05E08" at rank-1. /play 1
            // resolved against that stale data and played The Boys —
            // wrong content + smart-resume auto-jumped to 661s into
            // the wrong episode. See ~/Projects/spela/TODO.md entry
            // "stale-last-search-fallback — root cause CONFIRMED at
            // source 2026-05-25" for full repro.
            //
            // The Err-branch now writes an empty SearchResult carrying
            // the query string + error message — so the next /play N
            // bombs cleanly instead of replaying yesterday's stream.
            let empty = SearchResult {
                query: q.clone(),
                show: None,
                searching: None,
                error: Some(e.to_string()),
                torrent_available: false,
                results: vec![],
            };
            AppState::save_last_search(&state.state_dir, &empty);
            Json(json!({"error": e.to_string()}))
        }
    }
}

fn mark_known_dolby_vision_p5(state: &SharedState, results: &mut [crate::search::TorrentResult]) {
    let known = AppState::load(&state.state_dir).dolby_vision_p5_infohashes;
    for r in results {
        if known.contains(&r.info_hash.to_ascii_lowercase()) {
            r.dolby_vision_p5 = true;
        }
    }
}

/// How long a prepared title counts as prepared. The engine keeps a description and its peers
/// for 30 minutes, so asking again after 25 leaves no gap.
const PREPARED_FOR: std::time::Duration = std::time::Duration::from_secs(25 * 60);

/// Do for a title what showing its list does (`look_up_likely_plays`), before anyone searches:
/// ▶ on the start page searches and plays in one go, with no list to read meanwhile.
/// Descriptions and peer addresses only; no video before a deliberate play, and the stored
/// search is not touched, so result numbers keep their meaning.
fn prepare_play(state: &SharedState, query: String, is_tv: bool) {
    {
        let mut prepared = lock_recover(&state.prepared);
        prepared.retain(|_, at| at.elapsed() < PREPARED_FOR);
        if prepared.contains_key(&query) {
            return;
        }
        prepared.insert(query.clone(), Instant::now());
    }
    let state = state.clone();
    // Ends by itself: one search and the look-ups, each bounded inside.
    tokio::spawn(async move {
        let kind = if is_tv {
            crate::search::MediaKind::Tv
        } else {
            crate::search::MediaKind::Movie
        };
        let mut result = match state.search_engine.search(&query, kind, None, None).await {
            Ok(r) if !r.results.is_empty() => r,
            _ => {
                lock_recover(&state.prepared).remove(&query);
                return;
            }
        };
        mark_known_dolby_vision_p5(&state, &mut result.results);
        let show = result.show.as_ref();
        let language = show.and_then(|s| s.original_language.clone());
        let runtime_min = show.and_then(|s| s.runtime_min);
        // Ranked for VLC, the page's default target on a computer.
        crate::search::rank_results_mut_opts(
            &mut result.results,
            crate::search::RankOpts {
                transcoding: false,
                original_language: language.as_deref(),
                pref: crate::search::QualityPref::Auto,
                runtime_min,
            },
        );
        look_up_likely_plays(&state, &result.results);
        tracing::info!("prepared ahead of a play: {query}");
    });
}

/// What ▶ on the first Continue row and on the first New Episodes row would search for, in the
/// page's own words: (query, whether it is a series).
fn first_on_home(cont: &[Value], new_episodes: &[Value]) -> Vec<(String, bool)> {
    let marked = |name: Option<&str>, season: &Value, episode: &Value| {
        let name = name.filter(|n| !n.is_empty())?;
        Some(match (season.as_u64(), episode.as_u64()) {
            (Some(s), Some(e)) => (
                format!("{name} {}", crate::following::fmt_se(s as u32, e as u32)),
                true,
            ),
            _ => (name.to_string(), false),
        })
    };
    let first = cont.first().and_then(|r| {
        let name = r["show"].as_str().or(r["title"].as_str());
        marked(name, &r["season"], &r["episode"])
    });
    let next = new_episodes.first().and_then(|r| {
        let name = r["title"].as_str();
        marked(
            name,
            &r["next_unwatched_season"],
            &r["next_unwatched_episode"],
        )
    });
    first
        .into_iter()
        .chain(next.filter(|(_, tv)| *tv))
        .collect()
}

/// The results worth looking up when a list is shown: the one the play button takes, the one
/// that would run beside it if it is slow, and the next in line.
fn likely_plays(results: &[crate::search::TorrentResult]) -> Vec<&crate::search::TorrentResult> {
    let mut playable = results
        .iter()
        .filter(|r| !r.magnet.is_empty() && !r.plays_only_by_hand());
    let Some(first) = playable.next() else {
        return Vec::new();
    };
    let mut likely = vec![first];
    likely.extend(rivals_for(results, first.id).first());
    if let Some(next) = playable.find(|r| likely.iter().all(|l| l.id != r.id)) {
        likely.push(next);
    }
    likely
}

/// Ask the swarm about the likeliest plays of a list while it is being read. That takes 1 to
/// 5 s of a play otherwise. Descriptions only, never video (`TorrentEngine::look_up`).
fn look_up_likely_plays(state: &SharedState, results: &[crate::search::TorrentResult]) {
    for r in likely_plays(results) {
        let (engine, magnet) = (state.torrent_engine.clone(), r.magnet.clone());
        // Ends by itself: one question to the swarm, bounded inside.
        tokio::spawn(async move { engine.look_up(&magnet).await });
    }
}

#[derive(Default)]
struct PlaybackControl {
    gate: tokio::sync::Mutex<()>,
    active: Mutex<tokio_util::sync::CancellationToken>,
    next_job: std::sync::atomic::AtomicU64,
    jobs: Mutex<std::collections::BTreeMap<u64, Option<Value>>>,
    /// What the play in flight wants the viewer to know while it warms up. Today that
    /// is one thing: "source 2 did not deliver, trying source 3". `/progress` carries
    /// it, because a play that quietly switches source is indistinguishable from one
    /// that ignored the pick.
    note: Mutex<Option<String>>,
}

impl PlaybackControl {
    fn replace(&self) -> tokio_util::sync::CancellationToken {
        let mut active = lock_recover(&self.active);
        active.cancel();
        *active = tokio_util::sync::CancellationToken::new();
        active.clone()
    }

    /// Wait for the previous owner to let go of the shared transcoder, but never
    /// forever. `None` means it did not let go within `wait`.
    async fn own(&self, wait: std::time::Duration) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        tokio::time::timeout(wait, self.gate.lock()).await.ok()
    }
}

/// How long a new Play waits for the play before it to release the transcoder.
///
/// A cancelled play lets go at its next checkpoint. The longest stretches between
/// checkpoints are a source race plus a metadata fetch (15 s + 20 s) and a Chromecast
/// LOAD (bounded by `CAST_LOAD_TIMEOUT_SECS`), so ninety seconds is only ever reached
/// when something is genuinely stuck, and then the viewer gets an error to act on
/// instead of a spinner that never ends.
const PLAY_GATE_WAIT_SECS: u64 = 90;

/// How long Stop waits for the play in flight before it tears down regardless.
///
/// Stop must always answer. Tearing down under a play that has not let go yet is
/// safe: that play is already cancelled, so it stops its own torrent and cleans up
/// again (idempotent) at its next checkpoint, and if it had already sent the LOAD it
/// tells the Chromecast to stop on the way out.
const STOP_GATE_WAIT_SECS: u64 = 8;

/// Ceiling on the Chromecast LOAD, connect and app launch included. A healthy LOAD
/// takes a few seconds, and one that has to wake the TV perhaps fifteen. The socket
/// timeouts in `cast.rs` end a dead connection on their own; this is the outer bound
/// that keeps `do_play` from holding the transcoder while they do.
const CAST_LOAD_TIMEOUT_SECS: u64 = 60;

/// How long Stop waits for the Chromecast to confirm a STOP before it tears down the
/// backend anyway. A live device confirms in about a second. The request is not
/// withdrawn when the wait ends: it still reaches the TV if the device answers later.
const CAST_STOP_WAIT_SECS: u64 = 10;

/// Ceiling on the subtitle fetch (embedded-track extraction, OpenSubtitles, timing
/// sync). Its HTTP calls carry no timeout of their own, and subtitles are optional:
/// past this the play starts without them rather than not at all.
const SUBTITLE_FETCH_TIMEOUT_SECS: u64 = 60;

/// Total time the automatic walk down the ranked sources may take.
///
/// The walk used to stop after three sources, a count with no reason behind it
/// (`51120fd`, 2026-03-18): a film whose first three ranked sources were dead and
/// whose fourth worked was reported as unplayable. The bound that matters to a
/// viewer is how long they wait, so the walk is now limited by time and by the end
/// of the list. A dead source costs roughly 35 s (a 15 s race, then a 20 s metadata
/// timeout), so five minutes covers about eight of them.
const SOURCE_FALLBACK_BUDGET_SECS: u64 = 300;

fn cancelled_play() -> Json<Value> {
    Json(json!({"status": "cancelled", "cancelled": true}))
}

/// An error that says THIS SOURCE is the problem (dead swarm, unreadable file, a
/// stream that never started), so the next ranked source is worth trying.
///
/// Everything else is returned to the caller at once: a Chromecast that is off, a
/// full disk or a bad request fails the same way for every source, and walking the
/// whole list would only repeat it for five minutes.
fn source_error(message: String) -> Json<Value> {
    Json(json!({"error": message, "source_failed": true}))
}

fn error_implicates_source(v: &Value) -> bool {
    v.get("source_failed").and_then(Value::as_bool) == Some(true)
}

/// The source to try after result `rid` failed: the next result in ranked order that
/// has a magnet. The walk only goes DOWN the list. It never wraps to results ranked
/// above the pick, so a source the viewer chose deliberately is not silently
/// upgraded past (the same rule the source race follows).
pub(crate) fn next_fallback_source(
    results: &[crate::search::TorrentResult],
    rid: usize,
) -> Option<usize> {
    // The walk never lands on a cam copy, or on a release of a different film, by
    // itself (2026-10-04): when the real sources are exhausted the honest answer
    // is that nothing worked. A walk that STARTED on a marked result was asked
    // for one. See `TorrentResult::plays_only_by_hand`.
    let from_marked = results
        .iter()
        .find(|r| r.id == rid)
        .is_some_and(|r| r.plays_only_by_hand());
    results
        .iter()
        .filter(|r| r.id > rid && !r.magnet.is_empty())
        .filter(|r| from_marked || !r.plays_only_by_hand())
        .map(|r| r.id)
        .min()
}

/// What every refused cam play says. One string, so the remote, the CLI and the
/// voice assistant all report the same thing.
pub(crate) const NO_RELEASE_YET: &str =
    "No release yet. Only cam copies exist so far, filmed in a cinema.";

/// What a refused dub says. About THAT copy, not about the list: a client can
/// ask for a dub by number while the original sits two rows above it.
fn dub_refusal(languages: &[String]) -> String {
    let tagged = match languages {
        [] => String::new(),
        named => format!(" ({})", named.join("+")),
    };
    format!(
        "That copy is a dub{tagged}, not the original audio, so it does not play by itself. Pick it from the list to play it anyway."
    )
}

/// Why a marked result is not played by itself, in the words the viewer reads.
fn why_marked(result: &crate::search::TorrentResult) -> Option<String> {
    if let Some(year) = result.other_year {
        return Some(format!(
            "No release yet. The only source is a different film of the same name, from {year}."
        ));
    }
    if crate::search::is_cam_source(&result.title) {
        return Some(NO_RELEASE_YET.to_string());
    }
    result.dub.as_deref().map(dub_refusal)
}

/// A marked result plays only when it was asked for BY NAME (2026-10-04).
///
/// Three kinds are marked (`TorrentResult::plays_only_by_hand`): a cam copy
/// (Fredrik: cam and telesync "are generally not nice to watch", so a film that
/// has nothing else is reported as not released yet), a release of a DIFFERENT
/// film with the same title, and a DUB (2026-10-06, Fredrik: "If it's dubbed it
/// should not be auto played").
///
/// The gate is here, on the server, because every client plays "result 1"
/// without looking at it: the remote's play button, the one-tap rows, the CLI,
/// the voice assistant and the kiosk. A deliberate tap on a marked row sends
/// `allow_marked`. A play that names no search result (a bare magnet, a library
/// title) is not judged. `None` means the play may go ahead.
fn refusal_for_marked(
    req: &PlayRequest,
    search: Option<&crate::search::SearchResult>,
) -> Option<String> {
    if req.allow_marked == Some(true) {
        return None;
    }
    why_marked(
        search?
            .results
            .iter()
            .find(|r| Some(r.id) == req.result_id)?,
    )
}

/// The Chromecast a finished `do_play` is streaming to, read from its success value
/// (`"target": "chromecast:<device>"`). `None` for an error, a cancelled play or any
/// other target.
fn started_on_chromecast(value: &Value) -> Option<String> {
    if value.get("error").is_some() {
        return None;
    }
    value
        .get("target")
        .and_then(Value::as_str)
        .and_then(|target| target.strip_prefix("chromecast:"))
        .filter(|device| !device.is_empty())
        .map(String::from)
}

/// One line for the loading panel when the walk moves on.
fn fallback_note(failed_rid: usize, next_rid: usize) -> String {
    format!(
        "Source {} did not deliver, trying source {}…",
        failed_rid, next_rid
    )
}

/// Short request for mobile remotes: the task owns startup, the HTTP connection
/// only owns this receipt. Polling may stop while the phone app is backgrounded.
async fn handle_play_start(
    State(state): State<SharedState>,
    Json(mut req): Json<PlayRequest>,
) -> Json<Value> {
    let id = state
        .playback
        .next_job
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    {
        let mut jobs = lock_recover(&state.playback.jobs);
        jobs.insert(id, None);
        while jobs.len() > 8 {
            jobs.pop_first();
        }
    }
    tokio::spawn(async move {
        let worker_state = state.clone();
        let result = tokio::spawn(async move {
            play_request(&worker_state, &mut req, SourceFallback::WalkList).await
        })
        .await;
        let value = match result {
            Ok(Json(value)) => value,
            Err(e) => json!({"error": format!("Playback task failed: {e}")}),
        };
        if let Some(slot) = lock_recover(&state.playback.jobs).get_mut(&id) {
            *slot = Some(value);
        }
    });
    Json(json!({"job_id": id}))
}

async fn handle_play_job(
    State(state): State<SharedState>,
    AxumPath(id): AxumPath<u64>,
) -> Json<Value> {
    match lock_recover(&state.playback.jobs).get(&id) {
        Some(Some(value)) => Json(json!({"done": true, "result": value})),
        Some(None) => Json(json!({"done": false})),
        None => Json(
            json!({"done": true, "result": {"error": "Playback request expired; check Now before retrying"}}),
        ),
    }
}

async fn handle_play(
    State(state): State<SharedState>,
    Json(mut req): Json<PlayRequest>,
) -> Json<Value> {
    // A mobile browser can drop its HTTP connection when backgrounded. Dropping
    // this JoinHandle detaches the job; only a newer Play/Stop cancels startup.
    // Previously axum dropped do_play mid-warmup, leaving ffmpeg running but
    // never sending the LOAD to the Chromecast.
    match tokio::spawn(
        async move { play_request(&state, &mut req, SourceFallback::WalkList).await },
    )
    .await
    {
        Ok(result) => result,
        Err(e) => Json(json!({"error": format!("Playback task failed: {e}")})),
    }
}

/// What a play does when its source turns out to be dead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceFallback {
    /// Play exactly what was asked or fail. A boot-resume or a seek re-plays one
    /// known stream; a different release would be a different picture.
    None,
    /// Walk down the ranked sources until one delivers, the list ends or
    /// `SOURCE_FALLBACK_BUDGET_SECS` is spent.
    WalkList,
}

async fn play_request(
    state: &SharedState,
    req: &mut PlayRequest,
    fallback: SourceFallback,
) -> Json<Value> {
    // Snapshot before waiting: browsing on another client cannot change what a
    // retry means. A newer Play/Stop cancels this request, then waits for it to
    // release its resources before touching the shared transcoder.
    let search = AppState::load_last_search(&state.state_dir);
    // Before anything is cancelled: a refused play must not stop what is playing.
    if let Some(why) = refusal_for_marked(req, search.as_ref()) {
        return Json(json!({"error": why, "no_release_yet": true}));
    }
    if is_renderer_target(req.target.as_deref()) {
        return do_play(
            state,
            req,
            search.as_ref(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
    }
    let cancel = state.playback.replace();
    let Some(_owner) = state
        .playback
        .own(std::time::Duration::from_secs(PLAY_GATE_WAIT_SECS))
        .await
    else {
        tracing::error!(
            "play: the previous playback did not release the transcoder within {}s",
            PLAY_GATE_WAIT_SECS
        );
        return Json(json!({
            "error": "The previous playback is still shutting down. Try again in a moment."
        }));
    };
    if cancel.is_cancelled() {
        return cancelled_play();
    }
    let result = play_walking_sources(state, req, search.as_ref(), &cancel, fallback).await;
    // The note belongs to this play; a later one must not inherit it.
    *lock_recover(&state.playback.note) = None;
    result
}

/// What the source walk does after an attempt has failed.
#[derive(Debug, PartialEq, Eq)]
enum WalkStep {
    /// Try result `to` next; `from` is the one that just failed.
    Next { from: usize, to: usize },
    /// Report the failure as it stands: it was not the source's fault, the play did
    /// not come from a search, or nothing is ranked below it.
    GiveUp,
    /// Sources remain, but `SOURCE_FALLBACK_BUDGET_SECS` is spent.
    OutOfTime,
}

/// The whole fallback policy in one place, so it can be tested without a torrent,
/// a transcoder or a Chromecast.
fn walk_step(
    fallback: SourceFallback,
    failure: &Value,
    rid: Option<usize>,
    results: Option<&[crate::search::TorrentResult]>,
    elapsed: std::time::Duration,
) -> WalkStep {
    // Only a failure of the SOURCE is worth another source, and only for a play
    // that came from a search (a bare magnet has no list to walk).
    if fallback != SourceFallback::WalkList || !error_implicates_source(failure) {
        return WalkStep::GiveUp;
    }
    let (Some(rid), Some(results)) = (rid, results) else {
        return WalkStep::GiveUp;
    };
    let Some(next) = next_fallback_source(results, rid) else {
        return WalkStep::GiveUp;
    };
    if elapsed >= std::time::Duration::from_secs(SOURCE_FALLBACK_BUDGET_SECS) {
        return WalkStep::OutOfTime;
    }
    WalkStep::Next {
        from: rid,
        to: next,
    }
}

/// Play `req`, and when its source is dead walk down the ranked list (see
/// `SourceFallback`, `walk_step` and `SOURCE_FALLBACK_BUDGET_SECS`).
async fn play_walking_sources(
    state: &SharedState,
    req: &mut PlayRequest,
    search: Option<&crate::search::SearchResult>,
    cancel: &tokio_util::sync::CancellationToken,
    fallback: SourceFallback,
) -> Json<Value> {
    let started = Instant::now();
    let requested_rid = req.result_id;
    let mut tried = 0usize;
    loop {
        tried += 1;
        let Json(mut value) = do_play(state, req, search, cancel).await;
        if cancel.is_cancelled() {
            // Cancelled in the instant after it finished starting: the stream is on
            // the TV and on record. Withdraw it the same way `do_play` would have.
            if let Some(device) = started_on_chromecast(&value) {
                stop_receiver(state, device, None).await;
            }
            do_cleanup(state);
            return cancelled_play();
        }
        if value.get("error").is_none() {
            // Say what actually played when it is not what was tapped.
            if tried > 1 {
                value["fallback"] = json!({
                    "requested": requested_rid,
                    "playing": req.result_id,
                    "tried": tried,
                });
            }
            return Json(value);
        }
        let last_error = value["error"].as_str().unwrap_or("unknown").to_string();
        let step = walk_step(
            fallback,
            &value,
            req.result_id,
            search.map(|s| s.results.as_slice()),
            started.elapsed(),
        );
        match step {
            WalkStep::GiveUp => {
                if tried > 1 {
                    value["tried"] = json!(tried);
                    // A later source can fail for a reason that is not the source
                    // (the Chromecast went away); that error is already the right
                    // message and is passed on untouched.
                    if error_implicates_source(&value) {
                        value["error"] = json!(format!(
                            "No source worked: tried {} of them. Last error: {}",
                            tried, last_error
                        ));
                    }
                }
                return Json(value);
            }
            WalkStep::OutOfTime => {
                tracing::warn!(
                    "Source walk gave up after {}s and {} sources",
                    started.elapsed().as_secs(),
                    tried
                );
                value["tried"] = json!(tried);
                value["error"] = json!(format!(
                    "No source worked within {} minutes: tried {} of them. Last error: {}",
                    SOURCE_FALLBACK_BUDGET_SECS / 60,
                    tried,
                    last_error
                ));
                return Json(value);
            }
            WalkStep::Next { from, to } => {
                tracing::warn!("Play failed ({}), auto-trying result #{}", last_error, to);
                *lock_recover(&state.playback.note) = Some(fallback_note(from, to));
                // do_play has already cleaned up after itself on every error path
                // (ffmpeg killed, torrent paused). Repeating that here would race the
                // next attempt and can SIGTERM the ffmpeg it has just spawned, so the
                // walk only moves the request to the next result and re-enters.
                req.result_id = Some(to);
                req.magnet = None;
                req.file_index = None;
                req.duration = None;
                req.quality = None;
                req.size = None;
            }
        }
    }
}

/// Caller-facing error when a play request reaches the torrent fallback
/// with no usable magnet. Two distinct cases want different guidance:
///
/// * `has_title == true` — a title-only request (My-Library tap / AC-3.3,
///   or `spela play "<title>"`) that matched nothing in the local library
///   or any reachable remote origin and carries no torrent to fall back
///   to. "Missing magnet" is meaningless to that user; tell them no
///   playable source was found.
/// * `has_title == false` — a raw `/play` with neither magnet nor
///   `result_id`: the original CLI-oriented guidance is still correct.
///
/// May 19, 2026: introduced when `do_play`'s unconditional magnet gate
/// was moved from a precondition to the `if !is_local` torrent branch —
/// the precondition had made the entire My-Library bridge structurally
/// unreachable (every title-only tap died here before serve-library was
/// ever consulted). See the gate-deferral comment in `do_play`.
pub(crate) const fn magnet_required_error(has_title: bool) -> &'static str {
    if has_title {
        "Couldn't play: no playable source found for this title — it isn't in your library, \
         no library origin is reachable, and there's no torrent/magnet to fall back to."
    } else {
        "Missing magnet. Use 'spela play <N>' with a result number, or pass a magnet link."
    }
}

/// `target=renderer` (or its older name `shannon`): hand the play to the
/// configured renderer instead of casting or streaming it here.
pub(crate) fn is_renderer_target(target: Option<&str>) -> bool {
    matches!(target, Some("renderer") | Some("shannon"))
}

/// Rebuild a `PlayRequest` that re-plays the CURRENT stream from
/// absolute episode position `seek_to` (seconds). Used by
/// `/seek-retranscode` so a scrubber seek PAST the transcoded frontier
/// re-transcodes from that point (the user's "play from that time, not
/// the closest time") instead of clamping. Reuses the solid v3.4.3
/// do_play+`ss_offset` machinery — pure + unit-tested; the `do_play`
/// call is the integration boundary.
///
/// `current.target` is the `"<kind>:<cast_name>"` form do_play stored
/// (`format!("{}:{}", target, cast_name)`); split on the FIRST ':'.
/// `current.magnet` is `""` for a Local Bypass / library-bridge play
/// (v3.7.1) → map back to `None` so do_play takes the title-bridge
/// path, NOT the magnet/torrent path (exactly as the original library
/// tap did). NOTE: `CurrentStream` carries no `file_index`, so a
/// multi-file torrent re-play re-selects librqbit's default file —
/// acceptable: seek-retranscode's primary use is single-file library
/// plays; documented limitation, not a regression of normal play.
/// 2026-06-09: Build the JSON body forwarded to the renderer's
/// `kiosk daemon.service /watch` when `target=renderer` is
/// dispatched. Pure helper extracted from `do_play` so the body shape
/// can be unit-tested without standing up a TCP listener.
///
/// Three callable shapes:
///   - **magnet supplied** (search-based play, web-remote or CLI):
///     `{title, magnet, file_index?}` — spela-local takes the direct-play
///     branch (no /search, no library lookup).
///   - **no magnet, has title** (kiosk library tile, web-remote My-Library):
///     `{title, library:true}` — spela-local takes the library-bypass
///     branch (no /search, no TMDB, no Torrentio; the server's do_play routes
///     via Local Bypass + remote-origin /library/match).
///   - **empty-string magnet** (defensive — should never happen in
///     practice, but a caller that passes `Some("")` instead of `None`
///     gets the same library-bypass treatment as `None`).
///
/// The `library:true` signal is what closes the architectural gap that
/// previously routed kiosk library taps through spela-local's legacy
/// title-search branch → TMDB → Torrentio for plays that are by
/// definition LAN-local (the 2026-06-09 `Spring` → `Send Help (2024)`
/// incident; `fbf56c1` fixed the TMDB-side surface symptom, this helper
/// closes the architectural gap that lets the symptom matter at all).
pub(crate) fn build_renderer_dispatch_body(
    title: &str,
    magnet: Option<&str>,
    file_index: Option<u32>,
) -> serde_json::Value {
    let mut body_map = serde_json::Map::new();
    body_map.insert("title".into(), json!(title));
    let magnet_present = magnet.is_some_and(|s| !s.is_empty());
    if let Some(m) = magnet.filter(|s| !s.is_empty()) {
        body_map.insert("magnet".into(), json!(m));
    }
    if let Some(idx) = file_index {
        body_map.insert("file_index".into(), json!(idx));
    }
    if !magnet_present {
        body_map.insert("library".into(), json!(true));
    }
    serde_json::Value::Object(body_map)
}

pub(crate) fn replay_request_from_current(current: &CurrentStream, seek_to: f64) -> PlayRequest {
    let (target, cast_name) = match current.target.split_once(':') {
        Some((k, n)) => (Some(k.to_string()), Some(n.to_string())),
        None => (Some(current.target.clone()), None),
    };
    PlayRequest {
        magnet: if current.magnet.is_empty() {
            None
        } else {
            Some(current.magnet.clone())
        },
        result_id: None,
        target,
        cast_name,
        title: Some(current.title.clone()),
        file_index: None,
        no_subs: Some(!current.has_subtitles),
        no_intro: None,
        smooth: Some(current.smooth),
        subtitle_lang: current.subtitle_lang.clone(),
        imdb_id: current.imdb_id.clone(),
        show: current.show.clone(),
        season: current.season,
        episode: current.episode,
        seek_to: Some(seek_to),
        duration: current.duration,
        quality: current.quality.clone(),
        size: current.size.clone(),
        poster_url: current.poster_url.clone(),
        allow_marked: None,
        burn_subs: None,
    }
}

/// v3.7.7 — re-transcode the CURRENT stream from an absolute episode
/// position. The web scrubber calls this when the user seeks PAST the
/// transcoded frontier while still transcoding: instead of clamping to
/// the edge, re-transcode from that point. `/seek` (cast.seek) only
/// works WITHIN the transcoded window; this is the documented
/// server-side restart (do_play + `seek_to`/`-ss`, the v3.4.3
/// `ss_offset` path) wired to a real endpoint — `/api/seek-restart` was
/// a dead webtorrent-era stub. Works for library plays because the
/// v3.7.1 fix lets a title-only (no-magnet) do_play reach the bridge.
async fn handle_seek_retranscode(
    State(state): State<SharedState>,
    Json(req): Json<SeekRequest>,
) -> Json<Value> {
    let absolute = match req.t.or(req.seconds) {
        Some(p) if p.is_finite() && p >= 0.0 => p,
        _ => {
            return Json(json!({
                "error": "seek-retranscode needs a finite, non-negative absolute position"
            }))
        }
    };
    let current = match AppState::load(&state.state_dir).current {
        Some(c) => c,
        None => return Json(json!({"error": "No active stream to re-transcode"})),
    };
    let mut play = replay_request_from_current(&current, absolute);
    play_request(&state, &mut play, SourceFallback::None).await
}

async fn do_play(
    state: &SharedState,
    req: &mut PlayRequest,
    search: Option<&crate::search::SearchResult>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Json<Value> {
    // Cancellation is checked at resource boundaries, and every wait of more than a
    // few seconds between them also ends on cancel (the source race and the metadata
    // fetch are the exceptions: dropping a race mid-way would leak its probes). The
    // Chromecast LOAD is never abandoned by a cancel; only `CAST_LOAD_TIMEOUT_SECS`
    // ends it, and a STOP follows it. The next owner cannot start until this function
    // has completed cleanup.
    macro_rules! cancelled {
        ($pid:expr) => {
            if cancel.is_cancelled() {
                if $pid != 0 {
                    stop_torrent(state, $pid, false).await;
                }
                do_cleanup(state);
                return cancelled_play();
            }
        };
    }
    cancelled!(0);
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    let media_dir = std::fs::canonicalize(&media_dir).unwrap_or(media_dir);

    // 2026-07-04: the title's TMDB original_language, captured here so the
    // detect_codecs audio picker prefers the ORIGINAL-language track over an
    // English dub (see detect_codecs). None for magnet-direct plays.
    let mut preferred_audio_lang: Option<String> = None;

    // 2026-07-04: live warmup progress. Held in do_play's top scope so the RAII
    // guard drops (clearing `state.warmup`) on EVERY return path — success or
    // any of the many early error-returns below. Published at the point each
    // source path begins its real work (torrent start, or the transcode for a
    // Local Bypass play); `GET /progress` reads it for the SPA loading screen.
    let mut _warmup_guard: Option<WarmupGuard> = None;

    // Resolve result_id from last search — fills magnet, file_index, and metadata automatically
    if let Some(rid) = req.result_id {
        match search {
            Some(search) => {
                let result = search.results.iter().find(|r| r.id == rid);
                match result {
                    Some(r) => {
                        req.magnet = Some(r.magnet.clone());
                        preferred_audio_lang = search
                            .show
                            .as_ref()
                            .and_then(|s| s.original_language.clone());
                        req.file_index = req.file_index.or(r.file_index);
                        // Auto-fill metadata from the search context.
                        //
                        // A caller-supplied `title` is a DISPLAY label; the Local-Bypass
                        // matcher needs an episode-bearing IDENTITY. Until 2026-08-31 this
                        // was gated on `req.title.is_none()`, so ANY caller that sent a
                        // title suppressed the derivation — and the web remote always sends
                        // one (`d.show.title`, e.g. "Star City", with the episode stripped).
                        // `find_local_bypass_match`'s episode-strictness then saw no SxxExx,
                        // fell back to pure title matching, and a request for S01E02 played
                        // the S01E01 file already on disk. Reproduced live on iPhone.
                        //
                        // So: still never overwrite a caller title that already names an
                        // episode, but when it does NOT and the search context knows which
                        // episode we asked for, the derived identity wins. Movies are
                        // untouched (no markers on either side → same string as before).
                        if let Some(identity) = choose_bypass_title(
                            req.title.as_deref(),
                            search.show.as_ref().map(|s| s.title.as_str()),
                            search.searching.as_ref().map(|e| (e.season, e.episode)),
                            &r.title,
                        ) {
                            req.title = Some(identity);
                        }
                        if req.imdb_id.is_none() {
                            req.imdb_id = search.show.as_ref().and_then(|s| s.imdb_id.clone());
                        }
                        if req.show.is_none() {
                            req.show = search.show.as_ref().map(|s| s.title.clone());
                        }
                        if req.season.is_none() {
                            req.season = search.searching.as_ref().map(|e| e.season);
                        }
                        if req.episode.is_none() {
                            req.episode = search.searching.as_ref().map(|e| e.episode);
                        }
                        if req.quality.is_none() {
                            req.quality = Some(r.quality.clone());
                        }
                        if req.size.is_none() {
                            req.size = Some(r.size.clone());
                        }
                        if req.poster_url.is_none() {
                            req.poster_url =
                                search.show.as_ref().and_then(|s| s.poster_url.clone());
                        }
                        tracing::info!(
                            "Playing result #{}: {} (file_index: {:?})",
                            rid,
                            req.title.as_deref().unwrap_or("?"),
                            req.file_index
                        );
                    }
                    None => {
                        return Json(
                            json!({"error": format!("Result #{} not found in last search (have {})", rid, search.results.len())}),
                        )
                    }
                }
            }
            None => {
                return Json(
                    json!({"error": "No previous search results. Run 'spela search' first."}),
                )
            }
        }
    }

    // 2026-05-23: target="renderer" dispatch — the renderer's kiosk
    // is a peer playback target alongside Chromecasts ("This phone" /
    // chromecast: are the existing pair). Architecturally distinct
    // from chromecast/vlc paths: the server's spela does NOT transcode here.
    // Instead, we just notify the renderer's kiosk daemon at
    // `renderer_watch_url` (e.g. `http://192.168.1.30:8080/watch`) with
    // the title; the renderer's `spela-local`
    // shell client then does its own `/search` + `/play target=vlc`
    // round-trip, kicks off transcoding via the standard non-cast
    // HLS path, and decodes locally (HW via v4l2slh264dec when
    // available, SW playbin3+kmssink fallback). Avoids the
    // double-/play race that would occur if we transcoded here AND
    // the renderer's spela-local also called /play.
    //
    // Config knob: spela.toml `shannon_watch_url` overrides the
    // default for fleet rebinding. Empty = disable shannon target.
    let req_target = req
        .target
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if is_renderer_target(Some(req_target)) {
        let renderer_url = match state
            .config
            .renderer_watch_url
            .as_deref()
            .filter(|u| !u.is_empty())
        {
            Some(u) => u.to_string(),
            None => {
                return Json(json!({
                    "error": "No renderer is configured (set renderer_watch_url in config.toml)"
                }));
            }
        };
        let title_for_renderer = req
            .title
            .clone()
            .or_else(|| req.show.clone())
            .unwrap_or_default();
        if title_for_renderer.is_empty() {
            return Json(json!({
                "error": "target=renderer requires a title (or a result_id from a previous search)"
            }));
        }
        // 2026-05-26 — pass magnet + file_index through to the renderer's
        // spela-local. By this point in do_play, result_id resolution
        // (L936-990) has populated req.magnet/file_index from
        // last_search if the caller sent result_id. Forwarding them
        // lets spela-local SKIP its own /search round-trip and POST
        // /play with the EXACT magnet the user picked. Without this,
        // the renderer's own /search + /play 1 races against the ranker
        // (Torrentio order non-deterministic; HEVC↔H.264 mid-tier swaps
        // observed). Title-only fallback preserved for My-Library taps
        // and any caller that doesn't have a magnet.
        //
        // 2026-06-09 — `library` signal for the no-magnet case. By the
        // time `target=renderer` is checked, result_id resolution (above)
        // has filled magnet/file_index from last_search if the caller
        // was a search-based play. So "no magnet at this point" reliably
        // means "the user tapped a library entry" (kiosk My-Library tile
        // or web-remote My-Library). Forwarding `library:true` lets
        // spela-local skip its `/search` round-trip ENTIRELY and POST
        // `/play {title, target:"vlc"}` straight to the server, which routes
        // via Local Bypass + remote-origin `/library/match` — zero TMDB,
        // zero Torrentio, zero internet for a LAN-local play. Pre-fix,
        // every library-tile-tap hit TMDB+Torrentio through spela-local's
        // legacy title-search branch, surfacing wrong-title bugs even
        // for plays that should never have left the LAN (2026-06-09
        // `Spring` → `Send Help (2024)` incident: search.rs `fbf56c1`
        // fixed the surface symptom; this signal closes the architectural
        // gap that lets the surface symptom matter at all).
        let body = build_renderer_dispatch_body(
            &title_for_renderer,
            req.magnet.as_deref(),
            req.file_index,
        );
        let client = reqwest::Client::new();
        let post_result = client
            .post(&renderer_url)
            .header("Content-Type", "application/json")
            .json(&body)
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await;
        match post_result {
            Ok(resp) if resp.status().is_success() => {
                let direct_play = req.magnet.as_deref().is_some_and(|s| !s.is_empty());
                tracing::info!(
                    "target=renderer: dispatched '{}' to {} (direct_play={}, file_index={:?})",
                    title_for_renderer,
                    renderer_url,
                    direct_play,
                    req.file_index
                );
                return Json(json!({
                    "status": "dispatched_to_renderer",
                    "target": "renderer",
                    "title": title_for_renderer,
                    "renderer_url": renderer_url,
                    "direct_play": direct_play,
                }));
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                return Json(json!({
                    "error": format!("Renderer returned HTTP {}", code),
                    "renderer_url": renderer_url,
                }));
            }
            Err(e) => {
                return Json(json!({
                    "error": format!("Renderer unreachable: {}", e),
                    "renderer_url": renderer_url,
                }));
            }
        }
    }

    // May 19, 2026: the magnet is a TORRENT-PATH concern, NOT a do_play
    // precondition. A title-only request (My-Library tap / AC-3.3:
    // `{title,target}`, no magnet/result_id) MUST flow through the
    // local-library scan + remote-origin bridge below; a magnet is only
    // genuinely required if NO library/remote source is found and we
    // fall back to starting a torrent. The old unconditional gate here
    // made the entire My-Library bridge structurally unreachable —
    // every library tap died with "Missing magnet" before serve-library
    // was ever consulted. The requirement now lives at its real point of
    // need: the `if !is_local` torrent branch (see `magnet_required_error`).
    let magnet: Option<String> = req.magnet.as_ref().filter(|m| !m.is_empty()).cloned();
    // SSRF defense (Apr 30, 2026): librqbit's add_torrent fetches
    // http(s):// URLs as .torrent files — an SSRF pivot on the
    // unauthenticated surface. Validate ONLY when a magnet was actually
    // supplied; a title-only library play has nothing to validate.
    if let Some(m) = &magnet {
        if let Err(e) = torrent_engine::validate_magnet_uri(m) {
            return source_error(format!("Invalid magnet: {}", e));
        }
    }

    let title = req.title.clone().unwrap_or_else(|| "Unknown".into());

    // --- SMART DISK HYGIENE ---
    // Proactively prune stale media AND enforce the 10 GB cache cap via
    // LRU pressure eviction. `prune_to_fit` runs the age-based prune first,
    // then evicts oldest-first if still over cap — so the cap is a
    // self-maintaining upper bound instead of a hard refusal wall. The
    // active title is always protected. See `disk::prune_to_fit` for the
    // full rationale + Apr 15 2026 incident context.
    prune_media(state, &title, true).await;

    // Local Bypass System: Check if the movie already exists on disk.
    //
    // Apr 30, 2026: ~100 lines of file-scan + match-decision logic
    // extracted into the pure `find_local_bypass_match` helper, which
    // pins the title/year/quality/health decision matrix in 8 unit tests.
    // do_play just consumes the helper's Option<PathBuf> result.
    let mut server_url = String::new();
    let mut pid: u32 = 0;
    let mut is_local = false;
    let smooth_mode = req.smooth.unwrap_or(false);
    let expected_bytes = req
        .size
        .as_deref()
        .and_then(parse_size_to_bytes)
        .unwrap_or(0);
    let corrupt_files = AppState::load(&state.state_dir).corrupt_files;
    let target = req
        .target
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&AppState::load(&state.state_dir).preferences.default_target)
        .to_string();

    // v3.7.9 HLS cache HIT short-circuit. Compute the play's cache key
    // ONCE here from REQUEST INTENT (the only inputs available before the
    // torrent start) — imdb when present (search/torrent), else the
    // v3.7.8 title-hash (library/bypass: the 5th facet). The SAME
    // `play_cache_key` is reused at the CurrentStream fill-site below, so
    // cache-FILL and cache-HIT provably agree (computing it twice — once
    // from request-intent, once from post-resolution actuals — was the
    // trap: a library play would fill under one key and never hit). If a
    // COMPLETE cached set exists, set `is_local` (skips the torrent
    // block) and the transcode region serves the cached master via
    // `/hls_cache` instead of running ffmpeg.
    let subs_intent: Option<&str> = if req.no_subs.unwrap_or(false) {
        None
    } else {
        Some(req.subtitle_lang.as_deref().unwrap_or("eng"))
    };
    let intro_intent = !req.no_intro.unwrap_or(false)
        && dirs::home_dir()
            .map(|h| h.join(".config/spela/intro.mp4").exists())
            .unwrap_or(false);
    let play_cache_key = crate::hls_cache::resolve_cache_key(
        state.config.hls_cache_cap_mb,
        req.imdb_id.as_deref(),
        req.season,
        req.episode,
        subs_intent,
        intro_intent,
        Some(title.as_str()),
    )
    .map(|key| crate::hls_cache::scope_key_to_target(&key, &target));
    let cache_hit_key: Option<String> = play_cache_key
        .as_deref()
        .filter(|k| crate::hls_cache::is_cache_hit(&media_dir, k))
        .map(str::to_string);
    if let Some(ref hk) = cache_hit_key {
        is_local = true;
        tracing::info!("HLS cache HIT: {} — skipping torrent + ffmpeg", hk);
    }

    if req.title.is_some() && cache_hit_key.is_none() {
        // v3.6.0 Local Library Streaming: scan media_dir FIRST (existing
        // behaviour — torrent cache, lowest latency / no LAN hop), then each
        // configured extra library root in order. First healthy match wins.
        // media_dir precedence is deliberate. Empty `library_dirs` => roots
        // is just [media_dir] => byte-identical to pre-v3.6.0 behaviour.
        // See docs/LOCAL_LIBRARY_STREAMING_PLAN.md.
        let mut roots: Vec<std::path::PathBuf> = vec![media_dir.clone()];
        roots.extend(state.config.library_dirs());
        if let Some(local_path) = first_local_bypass_match(
            &roots,
            &title,
            req.quality.as_deref(),
            expected_bytes,
            &corrupt_files,
        ) {
            // The ranker judges the copy against the release this play was chosen as
            // (`on_disk_copy_judged_worse`). The chosen release is found in the last
            // search by its magnet; a play with no listed release behind it (a library
            // tap, a bare magnet) has nothing to compare and plays the copy as before.
            let transcoding = matches!(target.as_str(), "chromecast" | "renderer");
            let worse = req
                .magnet
                .as_deref()
                .filter(|m| !m.is_empty())
                .and_then(|m| {
                    let search = AppState::load_last_search(&state.state_dir)?;
                    let chosen = search.results.iter().find(|r| r.magnet == m)?.clone();
                    Some(on_disk_copy_judged_worse(
                        &search,
                        &chosen,
                        &local_path,
                        transcoding,
                    ))
                })
                .unwrap_or_default();
            if !worse.is_empty() {
                tracing::info!(
                    "Local Bypass: on-disk {:?} is worse than the chosen release on {} — \
                     not substituting",
                    local_path,
                    worse.join(", ")
                );
            } else {
                server_url = format!("file://{}", local_path.to_string_lossy());
                is_local = true;
            }
        }
    }

    // v3.6.0 Local Library Streaming — remote origin bridge. Fires ONLY
    // when the title had no LOCAL match (media_dir ∪ library_dirs) AND
    // origins are configured. The origin host serves the raw file over
    // Range HTTP; THIS server's existing detect_codecs + transcode_hls
    // path consumes it as an `http://` ffmpeg input exactly like any other
    // URL (the Chromecast still fetches HLS from THIS server — the origin
    // host never touches the Chromecast; per LOCAL_LIBRARY_STREAMING_PLAN
    // §4 the Chromecast route is uniformly the NVENC bridge). `is_local`
    // is set true because the source is a COMPLETE non-torrent file (no
    // download race → Reliability Mode + no progress gate apply; §5).
    // The carve-out is implicit + correct: downstream
    // `server_url.starts_with("file://")` guards (notably embedded-
    // subtitle extraction ~L1004) simply don't match an http:// URL and
    // fall back to OpenSubtitles — the intended behaviour for a remote
    // source whose container we can't cheaply pre-probe for sub tracks.
    if req.title.is_some() && !is_local && !state.config.remote_origins.is_empty() {
        // v3.6.3 cold-origin robustness. A remote origin's library often
        // sits on a USB HDD that spins down when idle; its FIRST
        // /library/match after a long gap blocks on drive spin-up (5-15s+).
        // A bare short timeout there silently fell back to torrent (wrong
        // source + wrong quality — the v3.6.2-era bug). Fix: distinguish
        // "origin DOWN" from "origin UP, drive waking":
        //   1. Liveness ping to /library/stream?h=<sentinel> — serve-library
        //      answers 410 in ~1ms WITHOUT touching the library FS, proving
        //      the origin process is reachable. Short timeout.
        //   2. Origin reachable → /library/match with a GENEROUS timeout
        //      that tolerates a worst-case cold spin-up: WAIT for the local
        //      path rather than torrenting.
        //   3. Liveness fails (timeout / conn refused) → origin genuinely
        //      down → fall through fast to torrent.
        // serve-library also self-warms its roots (see library_origin::run),
        // so in steady state the drive is never cold and this is just
        // belt-and-suspenders for post-Mac-wake / post-restart. Do NOT
        // shrink MATCH_TIMEOUT back down — that reintroduces the silent
        // torrent-fallback bug the user explicitly demanded gone.
        const REMOTE_ORIGIN_PING_TIMEOUT_SECS: u64 = 2;
        const REMOTE_ORIGIN_MATCH_TIMEOUT_SECS: u64 = 25;
        for origin in &state.config.remote_origins {
            let base = origin.trim_end_matches('/');
            let client = reqwest::Client::new();

            // 1. Liveness ping (no library-FS access on the origin side).
            let alive = matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(REMOTE_ORIGIN_PING_TIMEOUT_SECS),
                    client
                        .get(format!("{}/library/stream", base))
                        .query(&[("h", "__spela_liveness__")])
                        .send(),
                )
                .await,
                Ok(Ok(_))
            );
            if !alive {
                tracing::warn!(
                    "remote origin {} unreachable (liveness ping failed) — skipping (torrent fallback)",
                    base
                );
                continue;
            }

            // 2. Origin is up; allow a generous window for a cold library
            //    drive to spin up before the match returns.
            let mut q: Vec<(&str, String)> = vec![("title", title.clone())];
            if let Some(quality) = req.quality.as_deref() {
                q.push(("quality", quality.to_string()));
            }
            let resp = tokio::time::timeout(
                std::time::Duration::from_secs(REMOTE_ORIGIN_MATCH_TIMEOUT_SECS),
                client
                    .get(format!("{}/library/match", base))
                    .query(&q)
                    .send(),
            )
            .await;
            match resp {
                Ok(Ok(r)) if r.status().is_success() => {
                    if let Ok(v) = r.json::<serde_json::Value>().await {
                        if let Some(handle) = v.get("handle").and_then(|h| h.as_str()) {
                            server_url = build_remote_stream_url(base, handle);
                            is_local = true;
                            tracing::info!(
                                "Local Bypass (remote origin {}): matched '{}', streaming via {}",
                                base,
                                title,
                                server_url
                            );
                            break;
                        }
                    }
                }
                Ok(Ok(r)) => tracing::debug!(
                    "remote origin {} /library/match -> HTTP {}",
                    base,
                    r.status()
                ),
                Ok(Err(e)) => {
                    tracing::warn!("remote origin {} /library/match failed: {}", base, e)
                }
                Err(_) => tracing::warn!(
                    "remote origin {} /library/match timed out ({}s) despite liveness OK — torrent fallback",
                    base,
                    REMOTE_ORIGIN_MATCH_TIMEOUT_SECS
                ),
            }
        }
    }

    cancelled!(0);
    // Stop the previous stream's torrent (if any) before starting a new one.
    // The previous torrent's id lives in `app_state.current.pid`; we route
    // through `engine.stop`. `pid == 0` is Local Bypass — no torrent worker
    // to stop.
    let prev_pid = AppState::load(&state.state_dir)
        .current
        .as_ref()
        .map(|c| c.pid)
        .unwrap_or(0);
    if prev_pid != 0 {
        stop_torrent(state, prev_pid, false).await;
    }
    if let Some(old_fb_pid) = lock_recover(&state.ffmpeg_pid).take() {
        tracing::info!(
            "do_play: killing existing ffmpeg zombie (PID {})",
            old_fb_pid
        );
        torrent::kill_pid(old_fb_pid);
    }
    // Aggressive cleanup: delete the transcode file to break any lingering connections
    let ffmpeg_log = state.media_dir.join("transcoded_aac.mp4");
    if ffmpeg_log.exists() {
        let _ = std::fs::remove_file(&ffmpeg_log);
    }

    let mut app_state = AppState::load(&state.state_dir);
    app_state.current = None;
    let _ = app_state.save(&state.state_dir);

    // Apr 30, 2026 (M1): treat empty-string target the same as None.
    // Without this filter, a caller passing `{"target": ""}` would
    // bypass the cast block AND skip cast_health_monitor spawn AND
    // save `current.target = ":<cast_name>"` — silent broken-state.
    let cast_name = req
        .cast_name
        .clone()
        .or_else(|| app_state.preferences.chromecast_name.clone())
        .unwrap_or_else(|| state.config.default_device.clone());
    let no_subs = req.no_subs.unwrap_or(false);
    let sub_lang = req.subtitle_lang.clone().unwrap_or_else(|| "eng".into());

    // Start the torrent if NOT local. `pid` ends up tagging
    // `CurrentStream.pid` and `server_url` is the URL ffmpeg fetches from
    // (`http://stream_host:port/torrent/{id}/stream/{file_idx}` —
    // FileStream-backed via librqbit, served on the same axum router).
    // 2026-07-13: 4K/large sources ramp peers slower (bigger pieces, more
    // hashing) — the default 12s progress gate + 10s probe timeout give up
    // before a healthy-but-slow-starting 4K swarm delivers byte-0. Give 2160p
    // sources a longer runway on both gates. Detected from the search-result
    // quality label (set at result_id resolution). Function-scope so both the
    // progress gate (in the !is_local block) and the codec probe (in the
    // cache-miss block below) can read it.
    let is_large_source = req.quality.as_deref().is_some_and(|q| {
        let q = q.to_lowercase();
        q.contains("2160") || q.contains("4k") || q.contains("uhd")
    });
    let progress_gate_secs = if is_large_source { 30 } else { 12 };
    // 2026-07-13: probe patience (wait ONLY when we have to). A day-one
    // poisoned swarm stalls the FIRST bytes ~30s (decoys choke the opening)
    // then flows — measured: HotD S03E04 1080p delivered 0 bytes for ~30s,
    // then 11 MB. The old 10s non-large ceiling quit right before the
    // breakthrough ("couldn't load"). ffprobe returns the INSTANT the header
    // is readable, so a healthy source still probes in ~2s with ZERO added
    // latency; the 30s is only ever consumed when bytes are genuinely
    // stalled. A truly seedless source (0 peers) never reaches here — it
    // fails fast at the progress gate above, then handle_play rotates to the
    // next ranked source. Env-overridable (SPELA_PROBE_TIMEOUT_SECS) so a
    // "patient" deployment can trade start-latency for a stubborn swarm.
    let probe_timeout_secs: u64 = std::env::var("SPELA_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_large_source { 120 } else { 30 });
    if !is_local {
        // No local-library or remote-origin source was found. A torrent
        // is the only remaining path, so the magnet is genuinely
        // required HERE — deferred from the old unconditional gate that
        // had made the My-Library bridge unreachable (see above).
        let Some(magnet_selected) = magnet.as_deref() else {
            return Json(json!({
                "error": magnet_required_error(req.title.is_some())
            }));
        };

        // 2026-07-06 source racing (local, no debrid): Bypass has already
        // missed, so we're committed to a torrent. When the top pick's swarm
        // is weak, race the top-N releases and use whichever delivers bytes
        // first. The winner flows through the normal start path below —
        // `AlreadyManaged` continues its head-start download; losers were
        // stopped + deleted in-race. do_play's cleanup/cast invariants stay
        // untouched (this only chooses WHICH magnet to start).
        let raced_winner = maybe_race_sources(state, req, search).await;
        cancelled!(0);
        let magnet_owned: String = match &raced_winner {
            Some((m, fidx)) => {
                req.file_index = *fidx;
                m.clone()
            }
            None => magnet_selected.to_string(),
        };
        let magnet = magnet_owned.as_str();

        // Disk check: only required if we are going to start a NEW download
        if let Ok(Some(err)) = disk::check_space(&media_dir) {
            return Json(json!({"error": err}));
        }

        let result = match start_torrent_for_play(state, magnet, req.file_index).await {
            Ok(r) => r,
            Err(e) => return source_error(e.to_string()),
        };
        pid = result.0;
        server_url = result.1;
        cancelled!(pid);

        // 2026-07-04: publish warmup so GET /progress can report live
        // download + transcode progress while this whole block waits
        // (peer-connect, the 12s progress check, smooth-mode full download).
        _warmup_guard = Some(begin_warmup(
            state,
            req.title.clone(),
            Some(pid),
            &media_dir,
        ));

        // Self-healing: check download progress. A newer Play or Stop ends the wait
        // at once (the poll only reads, so dropping it mid-way leaves nothing behind).
        let delivering = tokio::select! {
            alive = check_torrent_progress(state, pid, progress_gate_secs) => alive,
            _ = cancel.cancelled() => true,
        };
        cancelled!(pid);
        if !delivering {
            tracing::warn!(
                "Torrent has no download progress after {}s — dead seeds",
                progress_gate_secs
            );
            stop_torrent(state, pid, false).await;
            prune_media(state, "", false).await; // Clean up any dead attempt
            return source_error(format!(
                "Torrent has no active seeds (0% after {}s)",
                progress_gate_secs
            ));
        }

        cancelled!(pid);
        if smooth_mode && target == "chromecast" {
            tracing::info!(
                "Smooth mode: waiting for torrent completion before local HLS transcode"
            );
            if let Err(e) = tokio::select! {
                r = wait_for_torrent_completion(state, pid, 14_400) => r,
                _ = cancel.cancelled() => Err(anyhow::anyhow!("Playback cancelled")),
            } {
                stop_torrent(state, pid, false).await;
                return source_error(format!("Smooth mode download-first gate failed: {}", e));
            }

            if let Some(local_path) = find_local_bypass_match(
                &media_dir,
                &title,
                req.quality.as_deref(),
                expected_bytes,
                &corrupt_files,
            ) {
                tracing::info!(
                    "Smooth mode: switching completed torrent to local-file source {:?}",
                    local_path
                );
                server_url = format!("file://{}", local_path.to_string_lossy());
                is_local = true;
            } else {
                return source_error(
                    "Smooth mode finished downloading but could not locate a healthy local source file"
                        .into(),
                );
            }
        }
    }

    // 2026-07-04: Local Bypass plays skip the torrent branch (no download) but
    // still have a transcode pre-buffer wait the user stares at. Publish warmup
    // now if the torrent path didn't (torrent_id=None → /progress reports
    // transcode-segment progress instead of download %).
    if _warmup_guard.is_none() {
        _warmup_guard = Some(begin_warmup(state, req.title.clone(), None, &media_dir));
    }

    cancelled!(pid);
    // Fetch subtitles FIRST (needed for burn-in during transcode)
    let mut has_subtitles = false;
    let mut subtitle_srt_path: Option<PathBuf> = None;
    // Apr 28, 2026: pass the local source MKV (Local Bypass plays only) so
    // subtitles.rs can prefer the embedded forced English track over
    // OpenSubtitles' SDH-flavored file. For webtorrent-served plays the
    // path is `http://...` and we skip embedded extraction (the file may be
    // partially-downloaded and missing the subtitle tracks).
    let local_source_for_subs: Option<PathBuf> = if server_url.starts_with("file://") {
        Some(PathBuf::from(&server_url[7..]))
    } else {
        None
    };
    // A film from the library carries no database id to fetch by, so take the
    // subtitle file beside it.
    if !no_subs && req.imdb_id.is_none() {
        subtitle_srt_path = local_source_for_subs
            .as_deref()
            .and_then(|film| subtitles::sidecar_subtitle(film, &media_dir));
        has_subtitles = subtitle_srt_path.is_some();
    }
    if !no_subs {
        if let Some(imdb_id) = &req.imdb_id {
            let client = reqwest::Client::new();
            // Bounded, and a newer Play or Stop ends it: subtitles must never be the
            // reason a play hangs or a Stop goes unanswered.
            let fetched = tokio::select! {
                r = tokio::time::timeout(
                    tokio::time::Duration::from_secs(SUBTITLE_FETCH_TIMEOUT_SECS),
                    subtitles::fetch_subtitles(
                        &client,
                        imdb_id,
                        req.season,
                        req.episode,
                        &sub_lang,
                        &state.media_dir,
                        local_source_for_subs.as_deref(),
                    ),
                ) => Some(r),
                _ = cancel.cancelled() => None,
            };
            match fetched {
                Some(Ok(Ok(Some(_vtt_path)))) => {
                    has_subtitles = true;
                    // Use the SRT version for ffmpeg burn-in (ffmpeg handles SRT natively)
                    subtitle_srt_path =
                        Some(state.media_dir.join(format!("subtitle_{}.srt", sub_lang)));
                    tracing::info!("Subtitles fetched ({})", sub_lang);
                }
                Some(Ok(Ok(None))) => tracing::info!("No subtitles found for {}", sub_lang),
                Some(Ok(Err(e))) => tracing::warn!("Subtitle fetch failed: {}", e),
                Some(Err(_)) => tracing::warn!(
                    "Subtitle fetch took over {}s, playing without subtitles",
                    SUBTITLE_FETCH_TIMEOUT_SECS
                ),
                // Cancelled: the check just below ends this play.
                None => {}
            }
        }
    }
    cancelled!(pid);

    let title = req.title.clone().unwrap_or_else(|| "Unknown".into());

    // Auto-resume from saved position if no explicit seek requested.
    //
    // Apr 15, 2026 UX fix: explicit `--seek N` (including `--seek 0`) is a
    // user-intentional action that must BYPASS auto-resume AND CLEAR any
    // stale high-water-mark. Principle: explicit user actions override
    // remembered state. Without this, running `spela play 3 --seek 0` to
    // restart an episode would silently resume at a saved 2236s position
    // because `save_position_smart`'s HWM logic preserved the old value.
    // The ONLY clean restart was `spela clear <imdb>` then `spela play 3`.
    // Apr 30, 2026 (M5): reject non-finite seek_to (NaN, ±infinity).
    // These flow through to ffmpeg's -ss arg AND to ss_offset which
    // cast_health_monitor uses for `absolute = current_time + ss_offset`
    // arithmetic. NaN comparisons are always false, silently corrupting
    // every HWM save thereafter. Filter at the do_play boundary.
    let user_explicitly_set_seek = req.seek_to.is_some_and(|t| t.is_finite());
    let mut seek_to = req.seek_to.filter(|t| t.is_finite());
    let mut auto_resumed_from: Option<f64> = None;
    if user_explicitly_set_seek {
        let mut app_state = AppState::load(&state.state_dir);
        let key = app_state.reset_position(req.imdb_id.clone(), req.title.clone());
        let _ = app_state.save(&state.state_dir);
        tracing::info!(
            "Explicit --seek {:?} overrides saved HWM for '{}' (cleared)",
            req.seek_to,
            key
        );
    } else {
        let app_state = AppState::load(&state.state_dir);
        let pos = app_state.get_position(req.imdb_id.clone(), req.title.clone());
        if pos > 30.0 {
            // Don't bother resuming if less than 30s in
            tracing::info!(
                "Auto-resume: found saved position for '{}' at {:.0}s",
                title,
                pos
            );
            seek_to = Some(pos);
            auto_resumed_from = Some(pos);
        }
    }

    // NOTE: previously `do_cleanup(&state)` was called here, but that path
    // invokes `stop_by_pid_file` → `kill_all_webtorrent()`, which SIGTERMs the
    // webtorrent we just started a few lines above (and then ffmpeg would
    // immediately fail with "Connection refused" on the now-dead server).
    // Pre-start cleanup already happened at the top of `do_play`.

    cancelled!(pid);
    // Codec detection + transcode decision
    let mut final_url = server_url.clone();
    let mut is_transcoded = false;
    // v3.7.9: hoisted so the cache-HIT branch and the cache-MISS
    // transcode branch both feed it. On a cache HIT we serve the cached
    // COMPLETE VOD master directly: is_transcoded stays false (so the
    // post-LOAD native `cast.seek` does the resume — cached set has
    // `#EXT-X-ENDLIST` → CrKey 1.56 VOD seek works — and ss_offset stays
    // 0, no ffmpeg `-ss`); duration comes from the cached EXTINF sum so
    // the cast enters Buffered/seekable mode. detect_codecs + the whole
    // transcode pipeline are skipped (the `cache_hit_key.is_none()` guard
    // below). The existing cast / CurrentStream / reaper /
    // cast_health_monitor path is UNCHANGED.
    let mut source_duration: Option<f64> = None;
    if let Some(ref hk) = cache_hit_key {
        final_url = format!(
            "http://{}:{}/hls_cache/{}/master.m3u8",
            state.config.stream_host, state.config.port, hk
        );
        source_duration = crate::hls_cache::cached_duration(&media_dir, hk).or(req.duration);
    }
    let no_intro = req.no_intro.unwrap_or(false);
    let intro_path = if no_intro {
        None
    } else {
        transcode::find_intro()
    };

    // v3.7.9: skip the ENTIRE detect_codecs + transcode pipeline on a
    // cache HIT (final_url / source_duration / is_transcoded were set
    // above). Closing brace is just before "// Cast to Chromecast".
    if cache_hit_key.is_none() {
        let codec_info = if is_local {
            transcode::detect_codecs(&server_url, preferred_audio_lang.as_deref())
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("Codec detection failed for local source: {}", e);
                    default_codec_info()
                })
        } else {
            let torrent_codec_detect_timeout_secs: u64 = probe_timeout_secs;
            // The probe can take up to two minutes on a large file. A newer Play or
            // Stop ends the wait instead of sitting it out.
            let probed = tokio::select! {
                r = tokio::time::timeout(
                    tokio::time::Duration::from_secs(torrent_codec_detect_timeout_secs),
                    transcode::detect_codecs(&server_url, preferred_audio_lang.as_deref()),
                ) => r,
                _ = cancel.cancelled() => Ok(Ok(default_codec_info())),
            };
            cancelled!(pid);
            match probed {
                Ok(Ok(info)) => info,
                Ok(Err(e)) => {
                    tracing::warn!("Torrent codec detection failed: {}", e);
                    stop_torrent(state, pid, false).await;
                    prune_media(state, "", false).await;
                    return source_error(format!("Torrent probe failed before playback: {}", e));
                }
                Err(_) => {
                    tracing::warn!(
                        "Torrent codec detection timed out after {}s — trying next source",
                        torrent_codec_detect_timeout_secs
                    );
                    stop_torrent(state, pid, false).await;
                    prune_media(state, "", false).await;
                    return source_error(format!(
                        "Torrent probe timed out after {}s before playback.",
                        torrent_codec_detect_timeout_secs
                    ));
                }
            }
        };
        cancelled!(pid);
        let video_codec = codec_info.video_codec;
        let audio_codec = codec_info.audio_codec;
        source_duration = codec_info.duration;
        let source_height = codec_info.height;
        let audio_stream = codec_info.audio_stream.clone();
        let audio_index = codec_info.audio_index;
        if let Some(dur) = source_duration {
            tracing::info!(
                "Source duration: {:.0}s ({:.0} min), preferred audio: {} (index {})",
                dur,
                dur / 60.0,
                audio_stream,
                audio_index
            );
        }

        let need_audio_tc = audio_codec
            .as_deref()
            .is_some_and(transcode::audio_needs_transcode);
        // May 12, 2026: the old CrKey 1.56 receiver is materially happier when
        // Chromecast-targeted HLS is a single canonical profile:
        // H.264 High@4.0, 30 fps, fixed 6 s GOP, AAC stereo. Merely wrapping a
        // "compatible" source in HLS still leaves too many source-dependent
        // variables in play (50 fps H.264 levels, undetected HEVC on partial
        // torrent probes, odd GOP cadence on copy paths). For Chromecast,
        // canonicalize the video stream unconditionally; other targets keep the
        // old codec-driven transcode decision.
        let need_video_tc = if target == "chromecast" {
            true
        } else {
            video_codec
                .as_deref()
                .is_some_and(transcode::video_needs_transcode)
        };
        let use_hls = should_use_hls_for_playback(
            &target,
            need_audio_tc,
            need_video_tc,
            intro_path.is_some(),
            subtitle_srt_path.is_some(),
            is_local,
        );

        if use_hls {
            let mut reasons = Vec::new();
            if target == "chromecast" {
                reasons.push("chromecast requires HLS delivery".into());
            }
            if need_audio_tc {
                reasons.push(format!("{} -> AAC", audio_codec.as_deref().unwrap_or("?")));
            }
            if need_video_tc {
                if target == "chromecast" {
                    reasons.push("canonical H.264 Chromecast transcode".into());
                } else {
                    reasons.push(format!(
                        "{} -> H.264 (NVENC)",
                        video_codec.as_deref().unwrap_or("?")
                    ));
                }
            }
            if subtitle_srt_path.is_some() {
                reasons.push("subtitle burn-in".into());
            }
            if intro_path.is_some() {
                reasons.push("intro clip".into());
            }
            if is_local && target != "chromecast" {
                reasons.push("local file served via ffmpeg pipeline".into());
            }
            tracing::info!("Using HLS pipeline: {}", reasons.join(" + "));

            let sub_path = subtitle_srt_path.as_deref();
            // Apr 15, 2026: switched from `transcode::transcode` (fragmented MP4
            // served via chunked-transfer at /stream/transcode, which Chromecast
            // Default Media Receiver rejects with player_state=IDLE) to
            // `transcode::transcode_hls` (HLS event playlist + fmp4 segments
            // served via /hls/playlist.m3u8 with proper Content-Length + Range).
            // See ~/Projects/spela/TODO.md § "Cast Pipeline Rework" for the full
            // trade-off analysis.
            // 2026-07-13: browser HEVC pass-through (fmp4 stream-copy). Any HEVC
            // source to a browser (non-chromecast) target is stream-COPIED into
            // fMP4/CMAF (full res + bitrate, no NVENC, no downscale); the browser
            // decodes HEVC natively via MSE. The invariant is HEVC→browser, NOT
            // "4K": ffmpeg's regular transcode_hls copies HEVC into MPEG-TS, which
            // a browser CANNOT play (and often emits 0 segments → 20s fail-fast),
            // so every HEVC-to-browser play MUST take this fmp4 path — regardless
            // of resolution, and regardless of whether height was detected (a
            // still-downloading torrent stream yields codec but often not height).
            // Subtitles are dropped here (burn-in needs a filter/re-encode; proper
            // subs = the queued WebVTT sidecar). Intro concat + mid-stream seek are
            // the only things that still force the re-encode path. The whole
            // Chromecast path (CrKey 1.56 can't do HEVC/4K) is unchanged.
            let want_4k_passthrough = target != "chromecast"
                && video_codec.as_deref().is_some_and(|c| {
                    let c = c.to_ascii_lowercase();
                    c == "hevc" || c == "h265" || c == "h.265"
                })
                && intro_path.is_none()
                && seek_to.unwrap_or(0.0) <= 0.0
                && !(req.burn_subs == Some(true) && sub_path.is_some());
            if want_4k_passthrough && sub_path.is_some() {
                tracing::info!("Browser HEVC pass-through: dropping burn-in subtitles (fmp4 stream-copy, no re-encode)");
            }
            let hls_result = if want_4k_passthrough {
                tracing::info!(
                    "Browser HEVC pass-through: fmp4 stream-copying {}p {} (no re-encode, no downscale)",
                    source_height.unwrap_or(0),
                    video_codec.as_deref().unwrap_or("hevc")
                );
                transcode::transcode_hls_passthrough(&server_url, &media_dir, audio_index).await
            } else {
                transcode::transcode_hls(
                    &server_url,
                    &media_dir,
                    sub_path,
                    intro_path.as_deref(),
                    need_video_tc,
                    seek_to,
                    audio_index,
                    target == "chromecast",
                )
                .await
            };
            match hls_result {
                Ok(hls_info) => {
                    // 2026-07-01: persist the ffprobed source duration next to
                    // the playlist so handle_hls_playlist's vod_manifest_padded
                    // path can pad even if CurrentStream.duration is missing at
                    // serve time (ffprobe race / concurrent-play state overwrite).
                    // Without this fallback an unknown duration silently degrades
                    // to the bare-live serve → the 15s live-edge stall returns
                    // (the exact failure that hit the Pantheon glhf resume). The
                    // file is co-located with the playlist, so it is auto-scoped
                    // and auto-wiped per transcode.
                    if let Some(d) = source_duration {
                        let _ = std::fs::write(
                            media_dir.join("transcoded_hls").join(".source_duration"),
                            d.to_string(),
                        );
                    }
                    let manifest_path = hls_info.manifest_path.clone();
                    let ffmpeg_pid = hls_info.ffmpeg_pid;
                    let prepared_hls_for_cast =
                        should_wait_for_complete_hls_before_cast(&target, is_local);
                    // Track ffmpeg PID for the post-playback reaper + cleanup
                    *lock_recover(&state.ffmpeg_pid) = Some(ffmpeg_pid);
                    if prepared_hls_for_cast {
                        tracing::info!(
                            "Local-file cast gate: fast-cast as soon as transcode races ahead of playback (full pre-transcode only as slow-source fallback)"
                        );
                        if let Err(e) = tokio::select! {
                            r = wait_for_complete_hls_before_cast(&manifest_path, ffmpeg_pid, source_duration) => r,
                            _ = cancel.cancelled() => Err(anyhow::anyhow!("Playback cancelled")),
                        } {
                            if pid != 0 {
                                stop_torrent(state, pid, false).await;
                            }
                            do_cleanup(state);
                            return source_error(format!(
                                "Chromecast local-HLS completion gate failed before cast: {}",
                                e
                            ));
                        }
                    } else {
                        // HLS pre-buffer: wait for the manifest + enough
                        // segments to survive the Chromecast's initial
                        // read-ahead burst.
                        //
                        // Apr 18, 2026 root cause fix: waiting for just 1
                        // segment caused the Chromecast to catch up to the
                        // transcode frontier after ~30s and start buffering
                        // (spinner). With intro concat + subtitle burn-in +
                        // seek, ffmpeg produces segments at ~1x realtime
                        // initially. The Chromecast consumes at 1x too, so
                        // 1-segment head start = 6 seconds of cushion,
                        // exhausted by segment 5.
                        //
                        // Fix: wait for 10 segments (~60s of content). At
                        // NVENC's ~3-6x realtime, this takes 10-20s of wall
                        // time. Gives the Chromecast a 60-second buffer
                        // before it can catch the frontier, by which time
                        // ffmpeg is well ahead.
                        let hls_dir = manifest_path
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| media_dir.join("transcoded_hls"));
                        // 2026-07-05: chromecast pre-buffer 20 → 10 segments.
                        // 20 primary segments ≈ 126s of content was the dominant
                        // torrent cold-start cost (barrage: 28–62s block time; the
                        // pre-buffer alone was ~40s). Every PLAYED torrent in the
                        // 20-title barrage sustained the transcode well past 20
                        // segments (final segs=23–27), so casting at 10 (≈60s
                        // buffer) leaves ample headroom — plus the Chromecast's own
                        // buffer and cast_health_monitor's 15s BUFFERING tolerance.
                        // Validated on the test instance (no new BUFFERING/STALLED
                        // events) before production. Next step (design): unify with
                        // the local-file `race_ahead_safe` gate so a fast swarm
                        // casts even sooner and a slow one waits longer — see
                        // docs/barrage_findings_2026_07_05.md.
                        // Both targets take 10 since 26b5ec2 halved the Chromecast pre-buffer from 20;
                        // the branch was left behind, not a policy.
                        let min_segments: usize = 10;
                        let seg_ext = if hls_info.fmp4 { "m4s" } else { "ts" };
                        let target_segment = hls_dir.join(format!(
                            "{}{:05}.{}",
                            hls_info.primary_segment_prefix, min_segments, seg_ext
                        ));
                        let target_low_segment = if hls_info.adaptive {
                            Some(hls_dir.join(format!("seg_1_{:05}.ts", min_segments)))
                        } else {
                            None
                        };
                        let prebuffer_timeout_secs: u64 = if intro_path.is_some() {
                            90
                        } else if !is_local && seek_to.unwrap_or(0.0) > 1.0 {
                            // Resumed torrent play — buffering 10 segments from a
                            // mid-file seek offset is slower; give it room.
                            150
                        } else {
                            60
                        };
                        let prebuffer_start = tokio::time::Instant::now();
                        let prebuffer_deadline = prebuffer_start
                            + tokio::time::Duration::from_secs(prebuffer_timeout_secs);
                        loop {
                            cancelled!(pid);
                            // May 13, 2026 v3.4.0: stream-start fail-fast. If ffmpeg
                            // has produced 0 segments after FAIL_FAST_STREAM_START_SECS
                            // (20 s), declare stream-start failure and return an error
                            // — `handle_play`'s existing auto-retry loop will bump
                            // result_id and re-enter do_play with the next search
                            // candidate. See `should_fail_fast_stream_start` doc for
                            // root cause + Apr/May 2026 incident anchor.
                            let elapsed_secs = prebuffer_start.elapsed().as_secs();
                            let seg_count = count_hls_segments(&hls_dir);
                            // A resumed torrent play seeks to a mid-file offset whose
                            // pieces download slower than a cold start's — give it a
                            // longer window before declaring "bad source" (else every
                            // source fails identically, as Fargo S01E05 did Aug 3).
                            let fail_fast_secs = if !is_local && seek_to.unwrap_or(0.0) > 1.0 {
                                RESUMED_TORRENT_FAIL_FAST_SECS
                            } else {
                                FAIL_FAST_STREAM_START_SECS
                            };
                            if should_fail_fast_with_deadline(
                                elapsed_secs,
                                seg_count,
                                fail_fast_secs,
                            ) {
                                tracing::error!(
                                    "HLS stream-start fail-fast: {}s elapsed with 0 segments. \
                                 Likely starved swarm or bad source — returning error so \
                                 handle_play's auto-retry loop can fall back to the next \
                                 result if one is available.",
                                    elapsed_secs
                                );
                                // Pause this source before giving up on it. The walk
                                // starts the next one right away, and a starved swarm
                                // left running would compete with it for the line.
                                if pid != 0 {
                                    stop_torrent(state, pid, false).await;
                                }
                                do_cleanup(state);
                                // Error message intentionally describes only what
                                // happened (not what will happen next); handle_play
                                // decides retry vs surface based on attempts remaining.
                                return source_error(format!(
                                    "Stream-start fail-fast: ffmpeg produced no HLS segments \
                                     in {elapsed_secs}s (likely starved swarm or bad source)."
                                ));
                            }
                            if tokio::time::Instant::now() > prebuffer_deadline {
                                tracing::warn!(
                                "HLS pre-buffer timeout ({}s) — casting with {} segments available",
                                prebuffer_timeout_secs,
                                seg_count
                            );
                                break;
                            }
                            // Near the end of a film there are fewer pieces than the
                            // target: once the film is converted to its end, that is
                            // all there will be.
                            let all_there = manifest_path.exists()
                                && target_segment.exists()
                                && target_low_segment
                                    .as_ref()
                                    .map(|p| p.exists())
                                    .unwrap_or(true);
                            if all_there || converted_to_the_end(&hls_dir) {
                                tracing::info!(
                                    "HLS pre-buffer ready: {} segments at {:?} (target was {})",
                                    seg_count,
                                    hls_dir,
                                    min_segments
                                );
                                break;
                            }
                            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                        }
                    }

                    // Cast URL is the HLS MASTER playlist (not the media
                    // playlist directly). Older Chromecast firmwares —
                    // confirmed live on CrKey 1.56 / Bedroom TV — refuse
                    // to load a bare media playlist without CODECS /
                    // RESOLUTION / BANDWIDTH hints. /hls/master.m3u8 wraps
                    // ffmpeg's media playlist with those hints synthetically.
                    // Chromecast resolves segment URLs against the master,
                    // and `playlist.m3u8` (relative) → `/hls/playlist.m3u8`,
                    // and `seg_00000.ts` (relative to playlist.m3u8) →
                    // `/hls/seg_00000.ts`.
                    final_url = format!(
                        "http://{}:{}/hls/master.m3u8",
                        state.config.stream_host, state.config.port
                    );
                    is_transcoded = true;

                    if sub_path.is_some() {
                        tracing::info!("Subtitles burned into video stream via NVENC");
                    }
                }
                Err(e) => {
                    if target == "chromecast" {
                        // A failed play leaves nothing running: its own torrent is
                        // paused (bytes kept). `do_cleanup` only knows the torrent of
                        // the stream on record, and this play is not on record yet.
                        if pid != 0 {
                            stop_torrent(state, pid, false).await;
                        }
                        return Json(json!({
                            "error": format!(
                                "Chromecast playback requires HLS delivery; refusing raw fallback after HLS preparation failed: {}",
                                e
                            )
                        }));
                    }
                    tracing::warn!("HLS transcode failed (casting original): {}", e);
                }
            }
        }
    } // end `if cache_hit_key.is_none()` — cache-MISS transcode region (v3.7.9)

    cancelled!(pid);
    // Cast to Chromecast
    if target == "chromecast" {
        // 2026-05-26 diagnose-add for cast-init silent-failure investigation.
        // The "torrent-stream + sparse + stale state" reproducer (TODO entry
        // 2026-05-24) left ffmpeg orphaned at 286% CPU for 13min with ZERO
        // cast-init log lines — neither cast_url, nor HLS master hit, nor
        // cast_health_monitor: started fired. Adding gate-by-gate tracing
        // through the cast block so the NEXT reproduction immediately points
        // at the exact silent-exit point. Costs ~50 bytes of log per cast;
        // surfaces the entire decision chain.
        tracing::info!(
            "cast-init [1/4]: entering chromecast block — final_url={} is_transcoded={} is_local={} cast_name={}",
            final_url, is_transcoded, is_local, cast_name
        );
        let state_clone = state.clone();
        let cast_name_clone = cast_name.clone();
        let url_clone = final_url.clone();
        // When duration is known, use Buffered (enables seeking). Otherwise Live.
        // Intro adds ~5s to total duration.
        let cast_duration = source_duration.map(|d| {
            let intro_secs = if intro_path.is_some() { 5.0 } else { 0.0 };
            d + intro_secs
        });
        // Pick the cast content_type from the URL: HLS manifests get the
        // official IANA media type which routes Default Media Receiver
        // through Shaka Player's HLS adapter; everything else (raw MP4,
        // direct file URLs) gets video/mp4.
        let cast_content_type: &str =
            if url_clone.ends_with(".m3u8") || url_clone.contains("/hls/playlist.m3u8") {
                "application/vnd.apple.mpegurl"
            } else {
                "video/mp4"
            };
        // Apr 28, 2026 (Apr 29 corrected): Build CastMetadata from the play
        // request. Gated by `config.rich_metadata_in_load`. When enabled,
        // DMR shows a poster + title splash on top of the playback view.
        // Does NOT govern the persistent progress-bar overlay — that's
        // stream-type-dependent (live HLS vs VOD HLS). Default off because
        // the splash adds clutter without solving the overlay axis. Full
        // case study: spela CLAUDE.md § "DMR overlay is stream-type-dependent,
        // not metadata-dependent".
        let cast_metadata = if state.config.rich_metadata_in_load {
            cast::CastMetadata {
                title: req.title.clone(),
                series_title: req.show.clone(),
                season: req.season,
                episode: req.episode,
                poster_url: req.poster_url.clone(),
                release_date: None,
            }
        } else {
            cast::CastMetadata::default()
        };
        let cast_metadata_clone = cast_metadata.clone();
        tracing::info!(
            "cast-init [2/4]: about to call cast.cast_url url={} content_type={} duration={:?} seek={:?}",
            url_clone, cast_content_type, cast_duration, seek_to
        );
        // Bounded: this play owns the transcoder until it returns, so a Chromecast
        // that never answers must not keep it (and every later Play) waiting. The
        // socket limits in `cast.rs` end the blocking call itself shortly after.
        let cast_result = tokio::time::timeout(
            std::time::Duration::from_secs(CAST_LOAD_TIMEOUT_SECS),
            tokio::task::spawn_blocking(move || {
                let mut cast = lock_recover(&state_clone.cast);
                cast.cast_url(
                    &cast_name_clone,
                    &url_clone,
                    cast_content_type,
                    cast_duration,
                    seek_to,
                    &cast_metadata_clone,
                )
            }),
        )
        .await;

        // Every failure below leaves nothing running. `do_cleanup` stops ffmpeg, but
        // it only knows the torrent of the stream on record and this play is not on
        // record yet, so its own torrent is paused here (bytes kept for a retry).
        // None of these are source failures: the next source would meet the same TV.
        match cast_result {
            Ok(Ok(Ok(_))) => {
                tracing::info!("cast-init [3/4]: cast_url returned Ok — proceeding to state save + monitor spawn");
            }
            Ok(Ok(Err(e))) => {
                if pid != 0 {
                    stop_torrent(state, pid, false).await;
                }
                do_cleanup(state);
                return Json(json!({
                    "error": format!("Cast failed: {}", e),
                    "url": final_url,
                    "recovery_suggestion": "Try 'spela targets' to discover devices, or check if TV is on"
                }));
            }
            Ok(Err(e)) => {
                if pid != 0 {
                    stop_torrent(state, pid, false).await;
                }
                do_cleanup(state);
                return Json(json!({"error": format!("Cast task failed: {}", e)}));
            }
            Err(_) => {
                tracing::error!(
                    "cast-init: '{}' did not answer the LOAD within {}s",
                    cast_name,
                    CAST_LOAD_TIMEOUT_SECS
                );
                // The abandoned LOAD may still reach the TV, after the stream it
                // points at is gone. Queue a STOP behind it (they share the cast
                // lock, so it runs once the LOAD has ended). It is dropped if a newer
                // Play has taken over by then.
                {
                    let state = state.clone();
                    let device = cast_name.clone();
                    let token = cancel.clone();
                    tokio::spawn(async move {
                        stop_receiver(&state, device, Some(token)).await;
                    });
                }
                if pid != 0 {
                    stop_torrent(state, pid, false).await;
                }
                do_cleanup(state);
                return Json(json!({
                    "error": format!(
                        "The Chromecast '{}' did not answer within {} seconds.",
                        cast_name, CAST_LOAD_TIMEOUT_SECS
                    ),
                    "url": final_url,
                    "recovery_suggestion": "Check that the TV is on and on the same network, then try again"
                }));
            }
        }

        // --- Seek Logic ---
        // If we are NOT transcoding, we must tell the Chromecast to seek
        // to the correct position after the media loads.
        // If we ARE transcoding, the stream itself already starts at the right
        // point (Fake Live seek), so calling an absolute seek(2843) on a 3-second
        // stream would cause a hang.
        if !is_transcoded {
            if let Some(pos) = seek_to {
                tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
                let state_clone = state.clone();
                let cast_name_clone = cast_name.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let mut cast = lock_recover(&state_clone.cast);
                    cast.seek(&cast_name_clone, pos)
                })
                .await;
            }
        }
    }

    if cancel.is_cancelled() && target == "chromecast" {
        // The LOAD is already on the TV. Whoever cancelled this play cannot take it
        // back reliably: Stop asks the device of the stream on record, and this play
        // is not on record yet. So the play that sent the LOAD withdraws it.
        stop_receiver(state, cast_name.clone(), None).await;
    }
    cancelled!(pid);
    // Save state
    let title = req.title.clone().unwrap_or_else(|| "Unknown".into());
    let duration = source_duration;

    // If seeking, save the baseline position immediately to state.json
    if let Some(pos) = seek_to {
        let (key, saved) =
            app_state.save_position_smart(req.imdb_id.clone(), req.title.clone(), pos, duration);
        if saved {
            let _ = app_state.save(&state.state_dir);
            tracing::info!(
                "Auto-resume: saved baseline position for '{}' at {}s",
                key,
                pos
            );
        }
    }

    // Apr 30, 2026 (L9): drop the historic 300-char magnet truncation —
    // magnets are typically 400-600 chars (multiple trackers), and the
    // truncation silently produced an unparseable saved-magnet on
    // restart. Memory cost of the full magnet in CurrentStream is
    // negligible.
    //
    // Apr 30, 2026 (L7): scrub poster_url to a known-safe TMDB CDN
    // origin before saving. The cast metadata is fetched by the
    // Chromecast directly, so an attacker-controlled URL becomes a
    // probe vector via the TV's request log.
    // The reaper below identifies its play by (pid, started_at): pid alone is
    // 0 for every cache hit and Local Bypass play.
    let play_started_at = Utc::now();
    app_state.current = Some(CurrentStream {
        // Empty when this is a library / remote-origin bridge play (no
        // torrent fallback) — consistent with the `pid == 0` Local-Bypass
        // convention. A torrent play always has Some(magnet) here.
        magnet: magnet.clone().unwrap_or_default(),
        title: title.clone(),
        show: req.show.clone(),
        season: req.season,
        episode: req.episode,
        imdb_id: req.imdb_id.clone(),
        target: format!("{}:{}", target, cast_name),
        url: final_url.clone(),
        started_at: play_started_at,
        pid,
        has_subtitles,
        subtitle_lang: if has_subtitles {
            Some(sub_lang.clone())
        } else {
            None
        },
        duration,
        quality: req.quality.clone(),
        size: req.size.clone(),
        poster_url: req
            .poster_url
            .as_deref()
            .filter(|u| is_valid_poster_url(u))
            .map(String::from),
        // Remember the -ss offset so cast_health_monitor can translate the
        // Chromecast's 0-based current_time into absolute source-timeline
        // position when it periodically calls save_position_smart.
        //
        // Apr 15, 2026: this value ONLY applies when we passed `-ss N` to
        // ffmpeg (the transcoded-HLS path). For non-transcoded streams,
        // spela calls `cast.seek(pos)` AFTER the cast starts, and the
        // Chromecast's `current_time` already reflects the seeked position
        // on its own timeline — adding ss_offset to it would double-count
        // and produce impossible "absolute" values (this is the bug that
        // made cast_health_monitor declare 176% of duration and clean up
        // the stream before it could play). So: ss_offset is only ever
        // non-zero on a transcoded play whose seek was done via ffmpeg.
        ss_offset: if is_transcoded {
            seek_to.unwrap_or(0.0)
        } else {
            0.0
        },
        smooth: smooth_mode,
        prepared_hls: is_transcoded && should_wait_for_complete_hls_before_cast(&target, is_local),
        // v3.5.0 HLS cache key — populated when caching is enabled AND this
        // play has metadata for a stable key AND it's an offset-zero
        // transcode (resumed plays don't produce a "full episode" output, so
        // they can't seed the cache). `do_cleanup` reads this back to decide
        // whether to atomically promote `transcoded_hls/` into the cache
        // root on ffmpeg natural-exit. See `hls_cache` module docs.
        // v3.7.9: REUSE the single early `play_cache_key` (request-intent
        // imdb-or-title key) so cache-FILL here and cache-HIT above
        // provably agree (computing it twice with divergent inputs was
        // the trap). None on a cache-HIT play (nothing new to fill), a
        // resumed/seek play (not a full-episode output), or when caching
        // is disabled (resolve_cache_key already returned None for cap 0).
        cache_key: if seek_to.is_none() && cache_hit_key.is_none() {
            play_cache_key.clone()
        } else {
            None
        },
    });
    let _ = app_state.save(&state.state_dir);

    // Spawn post-playback reaper: monitors pipeline, auto-cleans when movie ends.
    // Releases the librqbit-managed torrent (and reclaims its RAM) plus
    // cleans up the on-disk transcoded HLS segments.
    {
        let state = state.clone();
        let torrent_pid = pid;
        let title_for_log = title.clone();
        tokio::spawn(async move {
            // Wait for playback to establish before monitoring
            tokio::time::sleep(tokio::time::Duration::from_secs(120)).await;

            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;

                // Check if this stream is still the current one (user may have started another)
                let app_state = AppState::load(&state.state_dir);
                if !reaper_owns_current(app_state.current.as_ref(), torrent_pid, play_started_at) {
                    tracing::debug!("Reaper: stream replaced or stopped, exiting");
                    break;
                }

                // "Is the torrent worker still alive?" check.
                // For Local Bypass plays (`torrent_pid == 0`) the helper returns
                // `true` so the reaper relies entirely on ffmpeg liveness —
                // preserves the legacy behavior. For librqbit-managed torrents,
                // the helper does a still-managed-by-Session lookup via
                // `TorrentEngine::handle(id)`.
                let wt_alive = is_torrent_alive(&state, torrent_pid);
                let ffmpeg_alive = lock_recover(&state.ffmpeg_pid)
                    .map(|p| unsafe { torrent::kill_check(p) })
                    .unwrap_or(false);

                if !ffmpeg_alive && !wt_alive {
                    // Both dead — playback fully finished
                    tracing::info!(
                        "Reaper: all processes exited for '{}', cleaning up",
                        title_for_log
                    );
                    do_cleanup(&state);
                    break;
                }

                if !ffmpeg_alive && wt_alive {
                    // ffmpeg done, torrent still seeding. Compute a
                    // duration-aware grace period via the extracted helper
                    // `compute_reaper_grace_secs` — see its docs + tests for the
                    // full rationale and edge-case coverage.
                    let (source_duration, ss_offset) = {
                        let app_state = AppState::load(&state.state_dir);
                        match app_state.current.as_ref() {
                            Some(c) => (c.duration, c.ss_offset),
                            None => (None, 0.0),
                        }
                    };
                    let grace_secs = compute_reaper_grace_secs(source_duration, ss_offset);
                    tracing::info!(
                        "Reaper: ffmpeg finished for '{}', waiting {} grace period (duration={:?}s, ss_offset={:.0}s)...",
                        title_for_log,
                        if grace_secs >= 60 {
                            format!("{}m{}s", grace_secs / 60, grace_secs % 60)
                        } else {
                            format!("{}s", grace_secs)
                        },
                        source_duration,
                        ss_offset,
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(grace_secs)).await;

                    // A viewer still fetching segments is still watching (a long
                    // pause, a rewind): the grace period is an estimate, the
                    // segment requests are the observation. Wait it out.
                    while viewer_recently_fetched(
                        *lock_recover(&state.last_segment_hit),
                        std::time::Instant::now(),
                    ) && reaper_owns_current(
                        AppState::load(&state.state_dir).current.as_ref(),
                        torrent_pid,
                        play_started_at,
                    ) {
                        tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
                    }

                    // Re-check we're still the active stream
                    let app_state = AppState::load(&state.state_dir);
                    if reaper_owns_current(app_state.current.as_ref(), torrent_pid, play_started_at)
                    {
                        tracing::info!(
                            "Reaper: cleaning up torrent + media for '{}'",
                            title_for_log
                        );
                        do_cleanup(&state);
                    } else {
                        tracing::debug!("Reaper: stream changed during grace period");
                    }
                    break;
                }
            }
        });
    }

    // Spawn cast health monitor: detect the silent-failure case where the
    // Chromecast loaded the media but never started playing (or started then
    // ended unexpectedly because of a network blip, decoder error, app
    // eviction, ambient screensaver). rust_cast drops its connection after
    // cast_url returns OK, so spela's normal status endpoint reports its
    // local intent rather than the TV's actual playback state. Without this
    // monitor, a "blue cast icon" failure mode looks identical to a healthy
    // streaming session in `spela status`.
    if target == "chromecast" {
        tracing::info!(
            "cast-init [4/4]: spawning cast_health_monitor for '{}'",
            title
        );
        let state_for_monitor = state.clone();
        let cast_name_for_monitor = cast_name.clone();
        let title_for_monitor = title.clone();
        let started_at_for_monitor = app_state.current.as_ref().map(|c| c.started_at);
        tokio::spawn(async move {
            cast_health_monitor(
                state_for_monitor,
                cast_name_for_monitor,
                title_for_monitor,
                started_at_for_monitor,
            )
            .await;
        });
    }

    Json(json!({
        "status": "streaming",
        "pid": pid,
        "target": format!("{}:{}", target, cast_name),
        "title": title,
        "subtitles": has_subtitles,
        "url": final_url,
        // Apr 15, 2026: surfaces auto-resume to the CLI / voice-assistant
        // consumers. Some(pos) when do_play picked up a saved HWM,
        // None otherwise (fresh start, or explicit --seek that cleared HWM).
        "resumed_from": auto_resumed_from,
        // 2026-08-31: `resumed_from` alone is ambiguous for a browser client and
        // acting on it blind is actively harmful. When the resume was honoured by
        // ffmpeg's `-ss`, the stream ALREADY starts at that position and segment 0
        // IS the resume point — so a client that also seeks there would land
        // `resumed_from` seconds FURTHER in, past the transcode frontier, and stall.
        // When the resume was not applied to the transcode (a cache HIT serves the
        // complete set from 0 and expects the client to seek), it must seek.
        // `ss_offset` is what distinguishes the two: seek only when it is 0.
        //
        // MUST mirror the CurrentStream fill exactly (`if is_transcoded { seek_to }
        // else { 0.0 }`) — `seek_to` alone is NOT the offset. A cache HIT or a
        // direct local-file play can carry a `seek_to` from auto-resume while
        // running no ffmpeg at all, so its stream still starts at 0.
        "ss_offset": if is_transcoded { seek_to.unwrap_or(0.0) } else { 0.0 }
    }))
}

/// Shared cleanup: stop the active torrent + kill ffmpeg, delete transcoded
/// file, update state. The previous torrent's id is read from
/// `app_state.current.pid` and routed through `engine.stop(id, false)`
/// (keep files on disk for Local Bypass reuse). `do_cleanup` is sync; the
/// librqbit stop is async, so we fan it out via `tokio::spawn` — the
/// reaper / handle_stop already expect cleanup to complete in the
/// background, this matches that contract.
fn do_cleanup(state: &SharedState) {
    let app_state = crate::state::AppState::load(&state.state_dir);
    let prev_pid = app_state.current.as_ref().map(|c| c.pid).unwrap_or(0);

    if prev_pid != 0 {
        let state = state.clone();
        tokio::spawn(async move {
            stop_torrent(&state, prev_pid, false).await;
        });
    }

    if let Some(pid) = lock_recover(&state.ffmpeg_pid).take() {
        torrent::kill_pid(pid);
    }
    // Clear the scrubber's live-position cell — the stream is gone, so a stale
    // reading must not leak into the next stream's scrubber (the title-match
    // guard in handle_get_position also covers this, but clearing is cleaner).
    *lock_recover(&state.live_position) = None;
    // Kill any lingering ffmpeg or python http servers
    let _ = std::process::Command::new("pkill")
        .args(["-f", "python3 -m http.server 8889"])
        .output();
    // 2026-07-04: kill ANY ffmpeg still writing to the HLS scratch dir — not
    // just the tracked `state.ffmpeg_pid`. An ORPHAN transcode (e.g. one left
    // by a /play whose future was cancelled — the pre-300s-timeout proxy-abort
    // class) is NOT in `ffmpeg_pid`, so without this it keeps writing segments
    // during the remove_dir_all below → "Directory not empty" → stale segments
    // survive and pollute the NEXT play's transcode (mismatched segments →
    // Chromecast buffers forever). SIGKILL so it dies promptly; the retry loop
    // on the removal absorbs the ~100ms death latency.
    //
    // 2026-07-05 CRITICAL SCOPING FIX: the pattern MUST include THIS instance's
    // own media_dir. A bare "ffmpeg.*transcoded_hls" also matches a SECOND
    // spela instance's ffmpeg (a test instance at `.../media-test/transcoded_hls`
    // still contains "transcoded_hls"), so a test-instance cleanup SIGKILLed
    // production's LIVE Silo transcode mid-play → it died at 3 segments → the
    // Chromecast looped those ~18s in an endless recast loop (barrage incident).
    // Scoping to the full `<media_dir>/transcoded_hls` path makes the two
    // instances' patterns mutually non-matching (`media/transcoded_hls` is not
    // a substring of `media-test/transcoded_hls` and vice-versa).
    {
        let mut md = state.media_dir.clone();
        if let Ok(stripped) = md.strip_prefix("~/") {
            if let Some(home) = dirs::home_dir() {
                md = home.join(stripped);
            }
        }
        let md = std::fs::canonicalize(&md).unwrap_or(md);
        let scoped = md.join("transcoded_hls");
        crate::platform::kill_ffmpeg_writing(&scoped);
    }

    // --- CORRUPT-SOURCE DETECTION ---
    // Apr 30, 2026: scan ffmpeg.log for corruption symptoms (Hijack S02E05
    // MeGusta-class incident). If a Local-Bypass play just finished and the
    // log shows EBML / HEVC-ref / excessive-dup signals, mark the source
    // path so future Local Bypass scans skip it.
    if let Some(home) = dirs::home_dir() {
        let log_path = home.join(".spela").join("ffmpeg.log");
        if let Ok(log) = std::fs::read_to_string(&log_path) {
            if let Some(reason) = transcode::inspect_ffmpeg_log_for_corruption(&log) {
                let mut app_state = AppState::load(&state.state_dir);
                if let Some(current) = &app_state.current {
                    if let Some(source_path) = current.url.strip_prefix("file://") {
                        let source_path = source_path.to_string();
                        if app_state.corrupt_files.insert(source_path.clone()) {
                            tracing::warn!(
                                "Marking source as corrupt — {}: {}",
                                reason,
                                source_path
                            );
                            let _ = app_state.save(&state.state_dir);
                        }
                    }
                }
            }
        }
    }

    // --- AUTO-VERIFICATION MARKER ---
    // If the movie is physically full on disk, mark it as .spela_done
    // to enable instant Local Bypass for future requests.
    let app_state = crate::state::AppState::load(&state.state_dir);
    if let Some(current) = &app_state.current {
        let expected_bytes = current
            .size
            .as_deref()
            .and_then(parse_size_to_bytes)
            .unwrap_or(0);
        if expected_bytes == 0 {
            tracing::debug!(
                "Auto-Verification: skipping .spela_done for '{}' because expected byte size is unknown",
                current.title
            );
        }
        let mut target_dir = state.media_dir.clone();
        if target_dir.to_string_lossy().starts_with("~/") {
            if let Some(home) = dirs::home_dir() {
                target_dir = home.join(target_dir.strip_prefix("~/").unwrap());
            }
        }
        let target_dir = std::fs::canonicalize(&target_dir).unwrap_or(target_dir);

        // Find the movie folder by title
        if let Ok(entries) = std::fs::read_dir(&target_dir) {
            for entry in entries.flatten() {
                let folder_name = entry.file_name().to_string_lossy().to_string();
                if expected_bytes > 0 && title_tokens_match(&folder_name, &current.title) {
                    // Check for mp4/mkv files and verify physical completeness
                    if let Ok(sub_entries) = std::fs::read_dir(entry.path()) {
                        for sub_entry in sub_entries.flatten() {
                            let path = sub_entry.path();
                            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
                            if (ext == "mp4" || ext == "mkv")
                                && is_physically_full(&path, expected_bytes)
                            {
                                let marker_path = entry.path().join(".spela_done");
                                if !marker_path.exists() {
                                    let _ = std::fs::File::create(&marker_path);
                                    tracing::info!("Auto-Verification: Marked '{}' as .spela_done (Physically Full)", current.title);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Expand media_dir path (same logic as do_play) before trying to delete
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    let media_dir = std::fs::canonicalize(&media_dir).unwrap_or(media_dir);
    let transcoded = media_dir.join("transcoded_aac.mp4");
    if transcoded.exists() {
        let _ = std::fs::remove_file(&transcoded);
    }
    // Apr 15, 2026: also wipe the HLS output dir written by transcode_hls.
    // Each play creates fresh segments under transcoded_hls/; leaving stale
    // segments around would let the next play accidentally serve mismatched
    // content if the manifest from the previous run survives.
    let hls_dir = media_dir.join("transcoded_hls");
    if hls_dir.exists() {
        // May 13, 2026 (v3.5.0 HLS cache): atomically promote the transcoded
        // HLS dir into the persistent cache when this play was an offset-zero
        // transcode and ffmpeg natural-exited (manifest has #EXT-X-ENDLIST).
        // On success the transcoded_hls dir is RENAMED away (so the
        // subsequent remove_dir_all becomes a no-op). On any failure, the
        // existing delete proceeds as before — cache is best-effort.
        try_promote_to_hls_cache(state, &media_dir, &app_state, &hls_dir);

        if hls_dir.exists() {
            // 2026-07-04: retry past the ffmpeg-death race. `remove_dir_all`
            // returns ENOTEMPTY ("Directory not empty") if a just-SIGKILLed
            // ffmpeg writes one more segment between the signal and its exit.
            // Retry a few times with a short sleep so the dir is genuinely
            // wiped — a surviving dir leaks stale segments into the next play.
            let mut removed = false;
            for attempt in 0..4 {
                match std::fs::remove_dir_all(&hls_dir) {
                    Ok(()) => {
                        removed = true;
                        break;
                    }
                    Err(_) if attempt < 3 => {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                    }
                    Err(e) => {
                        tracing::warn!(
                            "do_cleanup: failed to remove HLS dir {:?} after retries: {}",
                            hls_dir,
                            e
                        );
                    }
                }
            }
            // Belt-and-suspenders: if the dir itself survived (rare), at least
            // purge its .ts so the next play can't serve mismatched segments.
            if !removed && hls_dir.exists() {
                if let Ok(entries) = std::fs::read_dir(&hls_dir) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if p.extension().is_some_and(|x| x == "ts" || x == "m3u8") {
                            let _ = std::fs::remove_file(&p);
                        }
                    }
                }
            }
        }
    }

    let mut app_state = AppState::load(&state.state_dir);
    app_state.stop_current();
    let _ = app_state.save(&state.state_dir);
}

/// May 13, 2026 (v3.5.0): atomic promotion of a successfully-transcoded HLS
/// dir into the persistent cache. Called from `do_cleanup` BEFORE the
/// transcoded_hls/ delete.
///
/// Required preconditions (any false → no-op, normal delete proceeds):
///   - cache cap is enabled (`config.hls_cache_cap_mb > 0`)
///   - current play has a `cache_key` (set in `do_play` only for resumable,
///     identifiable plays)
///   - the play was an offset-zero transcode (`ss_offset == 0.0`) — resumed
///     plays produce partial output that can't seed the cache
///   - every advertised H.264/AAC MPEG-TS variant covers the known source
///     duration, ends cleanly, and has all referenced segments on disk
///   - the cache dir for this key doesn't already exist (avoid clobbering
///     a previous successful cache fill; LRU handles staleness over time)
///
/// On success: atomic `rename(hls_dir → cache_root/<key>)`, marker file
/// written, LRU prune runs to keep total cache size ≤ cap. Caller's
/// existing `remove_dir_all` becomes a no-op because the source path is
/// gone.
///
/// Best-effort throughout: all I/O errors log + skip. Failure is fine —
/// cache stays empty for this key, next play of the same episode will
/// re-transcode and try again.
fn try_promote_to_hls_cache(
    state: &SharedState,
    media_dir: &std::path::Path,
    app_state: &AppState,
    hls_dir: &std::path::Path,
) {
    let cap_mb = state.config.hls_cache_cap_mb;
    if cap_mb == 0 {
        return;
    }
    let Some(current) = app_state.current.as_ref() else {
        return;
    };
    if current.ss_offset != 0.0 {
        return;
    }
    let Some(key) = current.cache_key.as_deref() else {
        return;
    };

    // ffmpeg also writes ENDLIST on an interrupted input. Validate every
    // advertised variant against the known source duration and its segment files.
    if !crate::hls_cache::validate_complete_output(hls_dir) {
        tracing::info!("HLS cache fill skipped: incomplete or incompatible output for {key}");
        return;
    }

    let cache_dir = crate::hls_cache::cache_dir_for_key(media_dir, key);
    if cache_dir.exists() {
        tracing::debug!(
            "HLS cache fill skipped for key {:?}: cache dir already exists",
            key
        );
        return;
    }
    if let Some(parent) = cache_dir.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(
                "HLS cache fill: failed to create cache root {:?}: {}",
                parent,
                e
            );
            return;
        }
    }

    match std::fs::rename(hls_dir, &cache_dir) {
        Ok(()) => {
            if let Err(e) = crate::hls_cache::mark_complete(&cache_dir) {
                tracing::warn!(
                    "HLS cache fill: rename ok but mark_complete failed for {:?}: {}",
                    cache_dir,
                    e
                );
                // Without the marker, this cache dir won't be hit on future
                // plays — LRU will evict it eventually. Don't undo the
                // rename; just log and move on.
            } else {
                tracing::info!(
                    "HLS cache: promoted transcode to {:?} ({} MB on disk)",
                    cache_dir,
                    crate::hls_cache::cache_dir_size_bytes(&cache_dir) / 1024 / 1024
                );
                let cap_bytes = cap_mb.saturating_mul(1024).saturating_mul(1024);
                let cache_root = crate::hls_cache::cache_root(media_dir);
                let evicted = crate::hls_cache::prune_cache_to_fit(&cache_root, cap_bytes);
                if evicted > 0 {
                    tracing::info!("HLS cache: LRU evicted {} entries", evicted);
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                "HLS cache fill: rename {:?} → {:?} failed: {}",
                hls_dir,
                cache_dir,
                e
            );
        }
    }
}

/// Background task that polls the Chromecast media session AFTER cast_url
/// returns OK, to detect the silent-failure case where the receiver loaded
/// the LOAD message but the player_state never reached Playing/Buffering
/// (the "blue cast icon" failure mode), or transitioned to Idle mid-stream
/// because of a network blip, decoder error, app eviction, or screensaver.
///
/// rust_cast drops its connection after `cast_url` returns, so without this
/// monitor spela has zero visibility into the TV's actual playback state and
/// `spela status` reports its local intent ("running: true, status: streaming")
/// while the TV is back to its ambient wallpaper. Apr 15, 2026 incident:
/// every cast attempt produced a healthy ffmpeg + a "streaming" status while
/// Bedroom TV showed nothing but the blue cast icon, with no failure surface.
///
/// Behavior:
///   - Sleeps `STARTUP_GRACE_SECS` so the receiver has time to actually load.
///   - Polls `cast.get_info()` every `POLL_INTERVAL_SECS`.
///   - Counts consecutive polls where `player_state` is Idle/Unknown OR the
///     query itself fails. After `IDLE_FAILURE_THRESHOLD` consecutive misses,
///     the cast is declared dead, the worker pipeline is cleaned up via
///     `do_cleanup`, and the task exits.
///   - Exits cleanly when the saved current stream is replaced by a different
///     `started_at` timestamp (a new `do_play` ran, this monitor is stale)
///     or when the saved state's `current` is None at all (someone called
///     `/stop` and we're done).
/// Compute the reaper's grace period after ffmpeg finishes, as a function of
/// source duration and the input seek offset. Extracted as a pure helper so
/// unit tests can pin the math for every operationally interesting scenario.
///
/// The grace period starts the moment ffmpeg exits (having transcoded the
/// entire source file to the HLS segment dir). At that moment, the Chromecast
/// is still playing the stream at 1x realtime, somewhere between "just
/// started" and "nearly done". The grace is the wall-clock time we're
/// willing to keep the segment dir alive before running `do_cleanup`.
///
/// Formula: `grace = max(remaining_content + 10 min cushion, 5 min floor)`
///
/// Where `remaining_content = (duration - ss_offset).max(0)` represents the
/// total playable wall-clock length of the transcoded stream (Chromecast
/// plays at 1x realtime, so `duration - ss_offset` seconds of source content
/// takes exactly `duration - ss_offset` seconds of wall time to play out).
/// The 10-minute cushion covers paused-mid-episode or user-rewind scenarios.
/// The 5-minute floor protects against degenerate durations (0, NaN, etc.).
///
/// When `duration` is unknown (None or ≤0), fall back to the historical
/// 45-minute hardcoded default — better than removing the safety net entirely.
///
/// Apr 15, 2026: this replaces a hardcoded 45-minute grace period that was
/// too SHORT for 63-minute TV episodes (ffmpeg at NVENC's 6x realtime finished
/// transcoding at ~11 min wall time, 45-min grace expired at 56 min wall time,
/// cleanup fired while the user was still at the 30-minute mark) and too LONG
/// for short movies.
pub fn compute_reaper_grace_secs(duration: Option<f64>, ss_offset: f64) -> u64 {
    const GRACE_CUSHION_SECS: u64 = 600; // 10 min
    const GRACE_FLOOR_SECS: u64 = 300; // 5 min
    const UNKNOWN_DURATION_DEFAULT_SECS: u64 = 2700; // 45 min — legacy fallback

    match duration {
        Some(dur) if dur > 0.0 => {
            let remaining = (dur - ss_offset).max(0.0) as u64;
            remaining
                .saturating_add(GRACE_CUSHION_SECS)
                .max(GRACE_FLOOR_SECS)
        }
        _ => UNKNOWN_DURATION_DEFAULT_SECS,
    }
}

/// Whether the reaper spawned for the play (`pid`, `started_at`) still owns
/// `current`. pid is 0 for every cache hit and Local Bypass play, so it cannot
/// identify a play on its own; `started_at` is set once per play.
pub fn reaper_owns_current(
    current: Option<&CurrentStream>,
    pid: u32,
    started_at: chrono::DateTime<Utc>,
) -> bool {
    matches!(current, Some(c) if c.pid == pid && c.started_at == started_at)
}

/// How recently a served HLS segment counts as someone watching.
pub const REAPER_ACTIVITY_WINDOW_SECS: u64 = 300;

pub fn viewer_recently_fetched(
    last_hit: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    last_hit
        .is_some_and(|t| now.saturating_duration_since(t).as_secs() < REAPER_ACTIVITY_WINDOW_SECS)
}

/// Sanity check for cast_health_monitor position saves.
///
/// Apr 15, 2026: added after a debug session where Chromecast reported a
/// phantom 30× jump in `current_time` in a single 60s wall-clock window —
/// most-likely a stale cast session that survived a spela restart combined
/// with a new ss_offset from auto-resume. Without this guard, the phantom
/// reading poisoned the saved HWM and the next play auto-resumed at an
/// impossible position (e.g. 88% through a brand-new episode).
///
/// Allowed: normal playback (delta_abs ≈ delta_wall), 2× playback rate,
/// plus 60s slack for clock skew and coarse polling cadence.
///
/// Blocked: any tick where the apparent absolute position has advanced
/// by more than `2.0 * delta_wall + 60.0`. Callers SKIP the save on a
/// suspicious tick and leave the baseline unchanged — a one-off glitch
/// self-heals on the next tick, a persistent glitch keeps skipping.
pub fn is_position_jump_suspicious(delta_wall_secs: f64, delta_abs_secs: f64) -> bool {
    if delta_wall_secs <= 0.0 {
        // First tick (no baseline) or clock glitch → never suspicious.
        return false;
    }
    delta_abs_secs > 2.0 * delta_wall_secs + 60.0
}

/// Minimum wall-clock age of a stream before we'll attempt `attempt_cast_recast`.
///
/// Apr 25, 2026: a stream that goes IDLE within its first minute is almost
/// certainly a LOAD-side failure (stream_host unreachable, DNS hairpin
/// broken, transcode not warm yet, Chromecast rejecting the manifest version).
/// Re-LOAD won't fix those — it just burns another 15 s of user patience
/// before the real cleanup. So we gate the recast on the stream having
/// actually played for a while; failures in that regime are far more likely
/// to be mid-stream CAF flakes that the device recovers from on a fresh LOAD.
pub const MIN_STREAM_AGE_FOR_RECAST_SECS: u64 = 60;

/// Apr 29, 2026: minimum wall-clock cooldown between recast attempts. Replaces
/// the original Apr 25 lifetime-cap-of-1 with a frequency-cap design.
///
/// Why the change: the cap-of-1 was correct for the failure class it was
/// built for (Apr 25 Living Room TV CrKey 1.56 mid-stream IDLE — single random
/// flake, one retry, give up if the retry doesn't work). It was wrong for
/// a different class we hit Apr 28-29: receiver IDLEs every ~15-30 minutes
/// of sustained playback, recovers with a recast for another 15-30 min,
/// IDLEs again. Each recast was successful recovery, not "burning cycles
/// on a wedge" — but the lifetime cap rejected them anyway, leaving the
/// user with a permanent dead stream. (Hijack S2E2 Apr 28-29 incident: 6
/// rapid Playing↔Buffering oscillations at 38-40 min into stream after
/// burning the recast budget on the first IDLE; would have benefited from
/// 2-3 more recasts to keep playback alive.)
///
/// The cap-of-1 conflated wedge-detection with attempt-limiting. They're
/// separate concerns: the WEDGE we're protecting against is rapid-fire
/// recast→IDLE→recast→IDLE within seconds (looks like infinite loop on a
/// truly broken device). That's a FREQUENCY property, not a lifetime
/// property — express it as a cooldown.
///
/// 90 seconds is well-above the maximum legitimate recast→Playing recovery
/// time (~15-25s observed) and well-below the minimum healthy-recast cycle
/// time we've seen (~3-15 minutes in practice).
pub const RECAST_COOLDOWN_SECS: u64 = 30;
// Apr 29, 2026 PM: lowered 90→30s. Reasoning:
//
// 90s was tuned against Apr 28's slow-fail pattern (15-min cycles). E2
// resume this morning exposed a faster-fail mode on the SAME device —
// CrKey 1.56 firmware locks the playback thread for ~63s at a time,
// recovers via recast, locks again ~70s later. The 90s cooldown rejected
// the 3rd recast (72s < 90s) → premature cleanup. Network probe during
// stalls confirmed receiver sent ZERO HTTP requests during BUFFERING
// windows: purely receiver-internal block, nothing for spela to fix on
// its own side. The recast IS the right answer — it kicks the receiver
// out of its frozen state with a fresh LOAD message.
//
// Why 30s and not 60s: the EFFECTIVE minimum-time-between-recasts on
// the BUFFERING-stall path is already MAX_BUFFERING_DURATION_SECS=60s —
// recast can't fire until 60s of continuous BUFFERING accumulates. So
// for the dominant failure mode (BUFFERING-stuck), cooldown=30 is
// functionally identical to cooldown=60. Cooldown only matters for
// IDLE-driven recasts (consecutive_failures hits threshold from 3
// polls × 5s = 15s of IDLE) — wedge protection there at 30s is still
// 2× the IDLE-detect window, which is plenty.
//
// Net effect: more responsive recovery on faster-degrading devices,
// no regression in wedge protection.

/// Apr 29, 2026 PM: lowered 60→30s. The earlier 60s value was conservative
/// against startup-buffering false positives (cold start legitimately takes
/// 20-30s of BUFFERING before reaching Playing). The cleaner answer is to
/// gate BUFFERING-stall on `stream_age >= MIN_STREAM_AGE_FOR_RECAST_SECS`
/// (the same startup floor the recast itself uses) and use a tighter mid-
/// stream threshold. With the gate, any stall longer than 30s past startup
/// triggers recovery 30 seconds earlier than before — user-visible freeze
/// drops from ~78s (60s detection + 3s LOAD + 15s recovery) to ~48s.
///
/// 30s is well above legitimate mid-stream buffering events: HLS rebuffer
/// 5-15s, recast-induced ~25s, in-stream seek ~15-25s. Receiver-internal
/// freezes (the actual failure we're catching) typically last 60-90s, well
/// above this threshold.
///
/// Apr 29, 2026: BUFFERING-too-long → escalate to recast.
///
/// Apr 18 fix established that BUFFERING is a TRANSIENT state (alive
/// receiver waiting for data, will recover). Killing on BUFFERING was
/// converting recoverable conditions into permanent stream death. But
/// "BUFFERING is transient" was implicit — never bounded by a timeout.
/// Apr 28-29 incident: receiver entered BUFFERING and stayed there
/// permanently (still BUFFERING when the user fell asleep 5+ minutes
/// later) with cast_health_monitor logging "BUFFERING (transient — not
/// incrementing failure counter)" forever.
///
/// This threshold makes "transient" mean what it says: a normal HLS
/// re-buffer takes 5-15 seconds; an aggressive seek takes ~30s; a
/// recast-induced buffer takes ~25s. 60s is well above all of these.
/// If the receiver is still BUFFERING at 60s, it's stalled — escalate
/// to the same path as IDLE (try recast subject to cooldown, else
/// cleanup).
pub const MAX_BUFFERING_DURATION_SECS: u64 = 30;
pub const FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS: u64 = 20;
pub const PREPARED_HLS_CHROMECAST_MAX_BUFFERING_DURATION_SECS: u64 = 15;

/// Decision: should `cast_health_monitor` attempt auto-recast before cleanup?
///
/// Apr 25, 2026 — added after the living-room CrKey 1.56 Chromecast repeatedly
/// entered `player_state=IDLE` mid-stream during sustained high-bitrate
/// BluRay H.264 playback (~7 Mbps). Pattern: healthy for ~11 minutes, then a
/// sudden transition to IDLE with no error surface the cast protocol will
/// hand us. The workers (webtorrent + ffmpeg) stay alive throughout; it's
/// purely a receiver-side flake. One recast attempt is free recovery when
/// the Chromecast just needs a new LOAD message.
///
/// Apr 29, 2026 — replaced lifetime cap-of-1 with rate limit. See
/// `RECAST_COOLDOWN_SECS` doc for rationale.
///
/// May 13, 2026 v3.4.2 — added `paused_in_session` HARD GATE. Anchored to the
/// Night Manager S02E05 incident the same evening: user paused at minute
/// 15:19, walked away for pee-break+sandwich (~20 min), the CrKey 1.56
/// Default Media Receiver unloaded its receiver app to save memory
/// (Paused → IDLE transition observed at 22:32:02), cast_health_monitor's
/// 3-poll IDLE-failure threshold fired, and the Apr 25 auto-recast logic
/// kicked in — issuing a fresh LOAD + seek(HWM) to "recover" what it
/// interpreted as a wedge. From the user's perspective: the episode
/// resumed playing while they were AFK; they returned to find content had
/// advanced past where they paused. Strongly stated preference: "I never
/// want that to happen."
///
/// The fix is structural: any session in which the user EVER pressed pause
/// disables auto-recast for the remainder of that session. User intent is
/// honored over receiver-flake heuristics. Manual recovery (TV remote play
/// button or `spela play` re-issue) remains available.
///
/// Returns true only when ALL of these hold:
///   - `paused_in_session == false` — user has NOT pressed pause this
///     session. Once pause is observed, recast is disabled for the whole
///     session (cleared by stream replacement, not by Playing-state
///     recovery — the Chromecast can transition Paused→Playing via several
///     paths that don't reflect user intent).
///   - `have_valid_hwm` — no point recasting if we can't restore position.
///   - `stream_age_secs >= MIN_STREAM_AGE_FOR_RECAST_SECS` — see constant doc.
///   - Either `secs_since_last_recast` is `None` (first recast this stream)
///     OR it's at least `RECAST_COOLDOWN_SECS` — frequency-cap that prevents
///     the rapid-fire wedge case (recast→IDLE→recast→IDLE in seconds) without
///     artificially stopping recoverable cycles.
pub fn should_attempt_recast(
    secs_since_last_recast: Option<u64>,
    stream_age_secs: u64,
    have_valid_hwm: bool,
    paused_in_session: bool,
) -> bool {
    if paused_in_session {
        return false;
    }
    have_valid_hwm
        && stream_age_secs >= MIN_STREAM_AGE_FOR_RECAST_SECS
        && match secs_since_last_recast {
            None => true, // first recast of this stream — always allowed
            Some(s) => s >= RECAST_COOLDOWN_SECS,
        }
}

/// May 13, 2026 v3.4.0 — stream-start fail-fast deadline.
///
/// If ffmpeg has been running this many seconds without producing a single
/// HLS segment, declare stream-start failure and abort so
/// `handle_play`'s existing auto-retry loop can fall back to the next
/// search result. Empirically calibrated:
///   - Well-seeded torrents (MeGusta-class, 1000+ seeds) produce the first
///     HLS segment within 5-10 s on the server's GTX 1650 NVENC (HEVC→H.264
///     transcode at ~3-6× realtime, first 6 s segment ready at ~1-2 s
///     wall once piece 0 lands).
///   - 20 s = 2-3× safety margin for slow-but-recoverable cases (HEVC
///     10-bit format detection adds CPU pixfmt convert; Chromecast adaptive
///     ladder needs both v0 + v1 streams).
///   - Faster fail-fast (e.g. 10 s) risks false-positives on legitimately
///     slow-but-eventual swarms; slower (e.g. 45 s) gives up too much of
///     the user's patience on the common bad-torrent case.
///
/// Companion to the existing 60 s pre-buffer timeout: that timeout
/// previously casted to the Chromecast with 0 segments (producing the
/// 75 s blue-cast icon failure mode), counting on `cast_health_monitor`
/// to reap the dead stream. Fail-fast replaces that with proactive
/// auto-fallback — same total user-facing wait dropped from 75 s to
/// ~20-25 s, AND the user gets a working stream from the next result
/// instead of a manual recovery.
pub const FAIL_FAST_STREAM_START_SECS: u64 = 20;

/// May 14, 2026 v3.4.3 — `spela seek` semantics: absolute-episode-position
/// vs stream-relative-position.
///
/// # Background
///
/// Pre-v3.4.3, `spela seek N` called `cast.seek(N)` directly on the rust_cast
/// handle. Chromecast's Default Media Receiver interprets `cast.seek(N)` as
/// "set `current_time = N` within the loaded media". For TRANSCODED plays
/// (the common case — every Chromecast play is transcoded), the loaded
/// media is a HLS stream whose internal timeline starts at 0 — even when
/// ffmpeg was invoked with `-ss 870` to start the transcode 14:30 into the
/// source episode. The Chromecast doesn't know about that 870s shift; it
/// only knows its own stream timeline.
///
/// Net effect: `spela seek N` meant "jump to N seconds into the transcoded
/// stream", which translates to "jump to N + ss_offset seconds into the
/// source episode". User says `spela seek 0` expecting to go to the start
/// of the episode; instead they jump to the start of the *transcode* —
/// which is 14:30 absolute on a play that resumed there. Confusing.
///
/// # Fix
///
/// `spela seek N` takes ABSOLUTE EPISODE POSITION. The server translates to
/// stream-relative `N - ss_offset` before calling `cast.seek`. This helper
/// owns that translation and the boundary-case errors:
///
/// - `absolute_pos < ss_offset`: can't seek backwards before the current
///   transcode's start window — `cast.seek` is bounded by the loaded
///   media. The fix points the user at `spela play --seek N` which
///   re-transcodes from the new offset (costs the re-transcode wait but
///   gets there).
/// - `absolute_pos > duration` (when known): past the end of the episode.
///   Refuses with an error.
/// - Negative or NaN/inf inputs: same defensive guard the playback path
///   uses for `seek_to` request fields.
///
/// On success: returns the stream-relative position (`absolute_pos -
/// ss_offset`) that `cast.seek` should be called with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SeekTargetError {
    /// Requested position is before the current transcode's start (the
    /// `-ss` value passed to ffmpeg). Native `cast.seek` can't reach it;
    /// caller must restart with new `-ss` (server-side restart).
    BeforeStreamStart {
        requested_absolute: f64,
        ss_offset: f64,
    },
    /// Requested position is past the known episode duration.
    PastEnd {
        requested_absolute: f64,
        duration: f64,
    },
    /// Input was negative, NaN, or infinite. Caller passed garbage.
    InvalidInput { requested_absolute: f64 },
}

impl SeekTargetError {
    /// Short user-facing message (one line, suitable for JSON error field).
    pub fn message(&self) -> String {
        match self {
            SeekTargetError::BeforeStreamStart {
                requested_absolute,
                ss_offset,
            } => format!(
                "Cannot seek to {:.0}s — current transcode starts at {:.0}s. \
                 Use `spela play <id> --seek {:.0}` to re-transcode from the new offset.",
                requested_absolute, ss_offset, requested_absolute
            ),
            SeekTargetError::PastEnd {
                requested_absolute,
                duration,
            } => format!(
                "Cannot seek to {:.0}s — past episode duration ({:.0}s).",
                requested_absolute, duration
            ),
            SeekTargetError::InvalidInput { requested_absolute } => format!(
                "Invalid seek target: {:?} (must be finite and non-negative).",
                requested_absolute
            ),
        }
    }
}

pub fn compute_cast_seek_target(
    absolute_pos: f64,
    ss_offset: f64,
    duration: Option<f64>,
) -> Result<f64, SeekTargetError> {
    if !absolute_pos.is_finite() || absolute_pos < 0.0 {
        return Err(SeekTargetError::InvalidInput {
            requested_absolute: absolute_pos,
        });
    }
    if absolute_pos < ss_offset {
        return Err(SeekTargetError::BeforeStreamStart {
            requested_absolute: absolute_pos,
            ss_offset,
        });
    }
    if let Some(dur) = duration {
        if dur > 0.0 && absolute_pos > dur {
            return Err(SeekTargetError::PastEnd {
                requested_absolute: absolute_pos,
                duration: dur,
            });
        }
    }
    Ok(absolute_pos - ss_offset)
}

/// Deadline-parameterised fail-fast. A resumed torrent play (`seek_to > 0` on a
/// non-local source) needs the seek-offset pieces to download before ffmpeg can
/// emit a segment — much slower than a cold-start's first piece — so it uses
/// `RESUMED_TORRENT_FAIL_FAST_SECS` instead of the 20s default. Aug 3 2026: a
/// Fargo S01E05 resume-to-41min failed EVERY source at 20s/0-segments; the seek
/// pieces simply hadn't arrived, and the "bad source" fail-fast killed each one.
/// Decision: should we declare a stream-start failure and return an error
/// for `handle_play`'s auto-retry loop to handle?
///
/// Anchored to the May 13 2026 Apr/May incident: Cinecalidad H.264 torrent
/// with 99 seeds blocked librqbit's first-piece fetch past ffmpeg's
/// reconnect budget; ffmpeg read 50 bytes + EOF + EBML parse failure →
/// 0 segments → 75 s blue-cast icon. Triggers when BOTH:
///   - `elapsed_secs >= FAIL_FAST_STREAM_START_SECS` (20 s)
///   - `segments_count == 0` (ffmpeg has produced nothing)
///
/// Two failure modes this catches together:
///   - **Torrent-side**: librqbit can't fetch the first piece (starved
///     swarm, bad source, dead peers). ffmpeg sees EOF/corrupt input,
///     no segments produced.
///   - **Encoder-side**: ffmpeg crashed during startup (bad EBML, broken
///     codec, NVENC pixel-format mismatch). 0 segments forever.
///
/// Both classes benefit equally from auto-fallback to the next search
/// result: different swarm AND different file, sidestepping both root
/// causes. The seed-disparity ranker (May 13 v3.4.0, search.rs) also
/// reduces incidence at the ranker layer; this fail-fast catches the
/// residue when the ranker's top pick still has issues.
/// SUPERSEDED WRAPPER REMOVED 2026-08-28: `should_fail_fast_stream_start` was a
/// thin shim over this with the default deadline, unreferenced outside its own
/// tests since the resumed-play variant landed. Its tests now call this directly
/// with `FAIL_FAST_STREAM_START_SECS`, so the policy stays pinned with no dead code.
///
pub fn should_fail_fast_with_deadline(
    elapsed_secs: u64,
    segments_count: usize,
    deadline_secs: u64,
) -> bool {
    elapsed_secs >= deadline_secs && segments_count == 0
}

/// Fail-fast deadline for a resumed torrent play — long enough for librqbit to
/// fetch the seek-offset pieces (prioritised via ffmpeg's Range request), the
/// warmup UI showing progress meanwhile.
pub const RESUMED_TORRENT_FAIL_FAST_SECS: u64 = 90;

/// Count `.ts` HLS segment files in the transcoded output directory.
/// Returns 0 on any filesystem error — the count is used for progress
/// logging and fail-fast gating, neither of which needs perfect accuracy.
/// Pulled out as a helper because the inline `read_dir`-and-filter pattern
/// appeared in 3 call sites in the pre-buffer loop (timeout log, success
/// log, fail-fast check); DRY also makes the call sites readable.
pub(crate) fn count_hls_segments(hls_dir: &std::path::Path) -> usize {
    std::fs::read_dir(hls_dir)
        .map(|d| {
            d.filter(|e| {
                e.as_ref()
                    .map(|e| {
                        e.path()
                            .extension()
                            .is_some_and(|ext| ext == "ts" || ext == "m4s")
                    })
                    .unwrap_or(false)
            })
            .count()
        })
        .unwrap_or(0)
}

/// Apr 30, 2026: BUFFERING-state decision (Apr 29 incident-pin).
///
/// "BUFFERING is transient" (Apr 18) but bound the transient claim
/// (Apr 29 PM): permanent BUFFERING past `max_buffering_secs` past the
/// startup window is a stall, escalate to recast/cleanup. During the
/// startup window, just reset the timer (cold-start patience —
/// recovering from cold start by killing the stream defeats the point).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferingDecision {
    /// Still under threshold — keep waiting.
    Transient,
    /// Crossed threshold during startup window — reset timer, no escalate.
    InStartupWindow,
    /// Crossed threshold past startup — escalate to cleanup/recast path.
    EscalateToCleanup,
}

pub(crate) fn evaluate_buffering_state(
    buffering_for_secs: u64,
    stream_age_secs: u64,
    max_buffering_secs: u64,
    min_stream_age_for_recast: u64,
) -> BufferingDecision {
    if buffering_for_secs >= max_buffering_secs {
        if stream_age_secs >= min_stream_age_for_recast {
            BufferingDecision::EscalateToCleanup
        } else {
            BufferingDecision::InStartupWindow
        }
    } else {
        BufferingDecision::Transient
    }
}

pub(crate) fn buffering_timeout_for_current_stream(current: Option<&CurrentStream>) -> u64 {
    match current {
        Some(c) if c.target.starts_with("chromecast:") && c.url.contains("/hls/") => {
            if c.prepared_hls {
                PREPARED_HLS_CHROMECAST_MAX_BUFFERING_DURATION_SECS
            } else {
                FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS
            }
        }
        _ => MAX_BUFFERING_DURATION_SECS,
    }
}

/// Apr 30, 2026: detect natural end-of-stream from playback position.
/// Used at IDLE-driven cleanup time to decide whether to clear the
/// saved HWM (next play of this title starts fresh, not at credits).
/// Returns false defensively if duration is unknown — bound for HLS
/// live (no ENDLIST) where we can't tell where the end is.
///
/// Apr 19 incident-pin: pre-fix the threshold was 0.92 which killed
/// Send Help (113 min, 1:43:54) with 8:42 of climax left. Current
/// HWM_CLEAR_FRACTION = 0.96 covers credits onset on modern features.
pub(crate) fn is_natural_eof(
    duration: Option<f64>,
    last_known_absolute: Option<f64>,
    hwm_clear_fraction: f64,
) -> bool {
    match (duration, last_known_absolute) {
        (Some(dur), Some(abs_pos)) if dur > 0.0 => abs_pos >= dur * hwm_clear_fraction,
        _ => false,
    }
}

/// Apr 30, 2026: position-save throttle. cast_health_monitor polls
/// every POLL_INTERVAL_SECS but persists state.json only every
/// `save_interval_secs`, gated on the absolute position being past
/// `minimum_position_secs` (matches do_play's auto-resume threshold —
/// no point saving a position the next play would ignore).
pub(crate) fn should_save_position(
    absolute: f64,
    last_saved: f64,
    save_interval_secs: f64,
    minimum_position_secs: f64,
) -> bool {
    absolute > minimum_position_secs && (absolute - last_saved).abs() >= save_interval_secs
}

/// Try to re-LOAD the current stream to the Chromecast and seek to the saved HWM.
///
/// Apr 25, 2026. This is the muscle behind `should_attempt_recast`. Sequence:
///   1. Pull the existing stream's URL from `CurrentStream`.
///   2. Infer cast `content_type` from URL suffix (HLS master → mpegurl).
///   3. Fire `cast_url` again — Default Media Receiver accepts a fresh LOAD
///      message and replaces its (idle) session with a new one starting at 0.
///   4. Fire `cast.seek(hwm - ss_offset)` — the HLS playlist's `t=0` is at
///      source `t=ss_offset`, so the within-HLS seek target is
///      `hwm_absolute - ss_offset` (clamped at 0).
///
/// Workers (webtorrent, ffmpeg, HLS dir) stay alive throughout — this is
/// purely client-side state recovery. If `cast_url` or `seek` fails, the
/// caller logs and falls through to `do_cleanup` as before.
///
/// The function parks both blocking Cast operations on `spawn_blocking` so
/// they don't starve the async runtime (rust_cast is synchronous).
async fn attempt_cast_recast(
    state: &SharedState,
    cast_name: &str,
    hwm_absolute: f64,
    ss_offset: f64,
    duration_hint: Option<f64>,
) -> anyhow::Result<()> {
    use anyhow::anyhow;

    // Pull the URL + metadata from state — the stream the monitor is
    // watching carries them on `CurrentStream`. Apr 28, 2026: gate the rich
    // metadata on `config.rich_metadata_in_load` (same rationale as do_play
    // — see config.rs comment). The recast must produce the SAME UI the
    // original LOAD did, otherwise mid-stream IDLE recovery would visibly
    // change the on-screen overlay (large↔small toggle).
    let (url, recast_metadata) = {
        let app_state = AppState::load(&state.state_dir);
        match app_state.current.as_ref() {
            Some(c) => (
                c.url.clone(),
                if state.config.rich_metadata_in_load {
                    cast::CastMetadata {
                        title: Some(c.title.clone()).filter(|t| !t.is_empty()),
                        series_title: c.show.clone(),
                        season: c.season,
                        episode: c.episode,
                        poster_url: c.poster_url.clone(),
                        release_date: None,
                    }
                } else {
                    cast::CastMetadata::default()
                },
            ),
            None => return Err(anyhow!("CurrentStream gone before recast could fire")),
        }
    };

    // HLS master playlists are the only LOAD URLs spela currently hands out,
    // but do the match-by-suffix anyway so this stays honest if the legacy
    // /stream/transcode fMP4 path gets re-enabled.
    let content_type = if url.ends_with(".m3u8") || url.contains("/hls/") {
        "application/vnd.apple.mpegurl"
    } else {
        "video/mp4"
    };

    // Re-LOAD on the receiver.
    let state_clone = state.clone();
    let cast_name_clone = cast_name.to_string();
    let url_clone = url.clone();
    let content_type_clone = content_type.to_string();
    let recast_metadata_clone = recast_metadata.clone();
    let load_outcome = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.cast_url(
            &cast_name_clone,
            &url_clone,
            &content_type_clone,
            duration_hint,
            None,
            &recast_metadata_clone,
        )
    })
    .await;

    match load_outcome {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(anyhow!("recast cast_url failed: {}", e)),
        Err(e) => return Err(anyhow!("recast cast_url spawn panic: {}", e)),
    }

    // Seek target within the HLS stream (HLS t=0 is source t=ss_offset).
    let seek_within_hls = (hwm_absolute - ss_offset).max(0.0);
    if seek_within_hls > 1.0 {
        let state_clone = state.clone();
        let cast_name_clone = cast_name.to_string();
        let seek_outcome = tokio::task::spawn_blocking(move || {
            let mut cast = lock_recover(&state_clone.cast);
            cast.seek(&cast_name_clone, seek_within_hls)
        })
        .await;
        if let Ok(Err(e)) = seek_outcome {
            // LOAD worked; SEEK didn't. Accept playback from ss_offset (user
            // loses what they watched since the last 30 s HWM save — worst case
            // ~30 s). Preferable to a full-restart cleanup.
            tracing::warn!(
                "attempt_cast_recast: LOAD succeeded but seek to {:.0}s within HLS failed: {} — continuing from ss_offset",
                seek_within_hls, e
            );
        }
    }

    Ok(())
}

async fn cast_health_monitor(
    state: SharedState,
    cast_name: String,
    title_for_log: String,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
) {
    use tokio::time::{sleep, Duration};

    const STARTUP_GRACE_SECS: u64 = 10;
    const POLL_INTERVAL_SECS: u64 = 5;
    const IDLE_FAILURE_THRESHOLD: u32 = 3;

    // Periodic position save: write the last known position every N seconds
    // (not every poll, to keep state.json writes cheap). This is the engine
    // that powers "resume from where I stopped" for the Default Media Receiver
    // path — the Custom Cast Receiver was supposed to POST /api/position every
    // 30s but it's blocked on Cast SDK registration, so we do the equivalent
    // server-side using the polling data we already have in hand.
    // Apr 15, 2026 addition.
    const POSITION_SAVE_INTERVAL_SECS: f64 = 30.0;
    // Near-end save-skip threshold: once absolute position crosses this
    // fraction of duration, `save_position_smart` would clear the entry
    // anyway — skip the call entirely to avoid log spam.
    //
    // Apr 19, 2026: this is intentionally the SAME constant as
    // `state::HWM_CLEAR_FRACTION`. We do NOT have a separate "cleanup" fraction
    // anymore. cast_health_monitor relies on:
    //   1. Chromecast reporting IDLE at real EOF (player_state match below)
    //   2. The Reaper's duration-aware grace period if the device stays alive
    // Those two paths handle cleanup. A percentage-based early-kill was doing
    // nothing except amputating the last 8% of films — see the Send Help
    // incident (Apr 19, 2026) where a 113-min film was killed at 1:43:54.

    sleep(Duration::from_secs(STARTUP_GRACE_SECS)).await;

    let started_at = match started_at {
        Some(s) => s,
        None => {
            tracing::warn!(
                "cast_health_monitor: no started_at recorded for '{}', exiting",
                title_for_log
            );
            return;
        }
    };

    // Snapshot the CurrentStream fields we need for position bookkeeping
    // at monitor start. Load them once — they don't change for the lifetime
    // of this stream (the monitor exits when started_at changes). This is
    // load-bearing for smart resume: `ss_offset` tells us how to translate
    // the Chromecast's 0-based current_time back into absolute source
    // timeline, and `imdb_id` / `title` / `duration` feed save_position_smart.
    let (ss_offset, imdb_id_snapshot, title_snapshot, duration_snapshot) = {
        let app_state = AppState::load(&state.state_dir);
        match app_state.current.as_ref() {
            Some(c) => (
                c.ss_offset,
                c.imdb_id.clone(),
                Some(c.title.clone()),
                c.duration,
            ),
            None => {
                tracing::warn!(
                    "cast_health_monitor: CurrentStream gone for '{}' at startup, exiting",
                    title_for_log
                );
                return;
            }
        }
    };

    let mut consecutive_failures: u32 = 0;
    let mut last_saved_position: f64 = ss_offset; // Baseline = the -ss we opened with
                                                  // Wall-clock timestamp of the last ACCEPTED save. Used by the sanity
                                                  // check in `is_position_jump_suspicious` to distinguish normal playback
                                                  // advance from stale-Chromecast-state glitches. Apr 15, 2026.
    let mut last_save_wall: Option<std::time::Instant> = Some(std::time::Instant::now());
    // Freshest absolute position seen while Chromecast was in a non-idle state.
    // Used at IDLE-driven cleanup time (Apr 19, 2026) to decide whether the
    // session ended past HWM_CLEAR_FRACTION — if so, we clear the saved HWM
    // so the next play of the same title starts fresh instead of auto-resuming
    // at the credits. Updated on every successful non-idle probe (not just
    // the 30-second save cadence), so at EOF we have current-to-within-5s data.
    let mut last_known_absolute: Option<f64> = None;
    // Apr 25, 2026 (rev. Apr 29 — see `RECAST_COOLDOWN_SECS` for rationale):
    // auto-recast state. `recast_attempts` stays as a diagnostic counter
    // (surfaced in the PRE-CLEANUP log) but no longer gates the recast
    // decision; `last_recast_at` does, via the rate-limit in
    // `should_attempt_recast`.
    let mut recast_attempts: u32 = 0;
    let mut last_recast_at: Option<std::time::Instant> = None;
    // Apr 29, 2026: tracking BUFFERING duration. BUFFERING is "transient" per
    // the Apr 18 rule, but a permanent BUFFERING is a stall (Apr 28-29
    // incident). When this exceeds `MAX_BUFFERING_DURATION_SECS`, escalate
    // to the recast/cleanup path the same way IDLE does.
    let mut buffering_started_at: Option<std::time::Instant> = None;
    let mut prev_player_state_upper: Option<String> = None;
    // v3.4.2 — sticky pause-in-session tracker. Set true when player_state
    // ever transitions to Paused; NEVER cleared by recovery back to Playing
    // because Chromecast can transition Paused→Playing via paths that don't
    // reflect user intent (cast_url-driven recast, app reload). Cleared only
    // by stream replacement (new `do_play` spawns a fresh monitor with this
    // back to false). Anchored to May 13 PM NM S02E05 incident — see
    // `should_attempt_recast` doc for full diagnosis.
    let mut paused_seen_in_session = false;
    tracing::info!(
        "cast_health_monitor: started for '{}' on '{}' (poll every {}s, fail after {} consecutive idle/error, ss_offset={:.0}s, save every {}s)",
        title_for_log, cast_name, POLL_INTERVAL_SECS, IDLE_FAILURE_THRESHOLD,
        ss_offset, POSITION_SAVE_INTERVAL_SECS
    );

    loop {
        // Identity check: are we still the active stream?
        let (still_active, buffering_timeout_secs) = {
            let app_state = AppState::load(&state.state_dir);
            let current = app_state.current.as_ref();
            (
                current.map(|c| c.started_at == started_at).unwrap_or(false),
                buffering_timeout_for_current_stream(current),
            )
        };
        if !still_active {
            tracing::info!(
                "cast_health_monitor: stream '{}' replaced or stopped, exiting",
                title_for_log
            );
            return;
        }

        // Probe the Chromecast in a blocking task — rust_cast is sync.
        let state_clone = state.clone();
        let cast_name_clone = cast_name.clone();
        let probe_result = tokio::task::spawn_blocking(move || {
            let mut cast = lock_recover(&state_clone.cast);
            cast.get_info(&cast_name_clone)
        })
        .await;

        match probe_result {
            Ok(Ok(info)) => {
                let player_state_upper = info.player_state.to_uppercase();
                let is_dead = matches!(player_state_upper.as_str(), "IDLE" | "UNKNOWN" | "");
                let is_buffering = player_state_upper == "BUFFERING";
                // v3.4.2 — once observed, stays true for the rest of this
                // session. See `paused_seen_in_session` declaration above.
                if player_state_upper == "PAUSED" {
                    paused_seen_in_session = true;
                }

                // Apr 25, 2026: log every state transition at INFO. This is the
                // cheap half of the diagnostic upgrade — with `idle_reason`
                // now surfaced through PlaybackInfo, a single line tells us
                // whether an IDLE was Finished (natural EOF), Interrupted
                // (old-CrKey mid-stream death), Cancelled (user action), or
                // Error (manifest/codec rejection). Per-poll verbosity stays
                // at DEBUG via the existing log.
                if prev_player_state_upper.as_deref() != Some(player_state_upper.as_str()) {
                    tracing::info!(
                        "cast_health_monitor: '{}' state transition: {:?} → {} idle_reason={:?} time={:.0}s media_session={:?}",
                        title_for_log,
                        prev_player_state_upper.as_deref().unwrap_or("<init>"),
                        info.player_state,
                        info.idle_reason,
                        info.current_time,
                        info.media_session_id
                    );
                    prev_player_state_upper = Some(player_state_upper.clone());
                }

                if is_dead {
                    // May 1, 2026 (Wilderpeople movie-night fallout, second
                    // bug after the loopback fix): cold-start grace for
                    // IDLE. When `media_session_id` is None, the cast LOAD
                    // hasn't completed yet — the Chromecast is still
                    // initializing the receiver app, fetching the master
                    // playlist, parsing it, and allocating a session. This
                    // can take 25-60s on a cold Default Media Receiver.
                    // Treating that IDLE as a failure replicates the Apr 18
                    // anti-pattern of auto-killing transient states (the
                    // "fix" becomes the failure, per CLAUDE.md). Mirror the
                    // BUFFERING startup-window protection: no failure
                    // increment until either the LOAD completes
                    // (media_session_id becomes Some(_)) OR stream_age
                    // crosses MIN_STREAM_AGE_FOR_RECAST_SECS=60s. After
                    // that, IDLE is treated as a real death signal as
                    // before.
                    let stream_age_secs = Utc::now()
                        .signed_duration_since(started_at)
                        .num_seconds()
                        .max(0) as u64;
                    let in_cold_start = is_idle_in_cold_start_window(
                        info.media_session_id,
                        prev_player_state_upper.as_deref(),
                        stream_age_secs,
                        MIN_STREAM_AGE_FOR_RECAST_SECS,
                    );
                    if in_cold_start {
                        tracing::info!(
                            "cast_health_monitor: '{}' IDLE during cold-start (stream_age={}s < {}s, no media_session yet) — not counting as failure (LOAD still in progress)",
                            title_for_log, stream_age_secs, MIN_STREAM_AGE_FOR_RECAST_SECS
                        );
                    } else {
                        consecutive_failures += 1;
                        tracing::warn!(
                            "cast_health_monitor: '{}' player_state={} idle_reason={:?} media_session={:?} ({}/{} consecutive idle polls before cleanup)",
                            title_for_log, info.player_state, info.idle_reason, info.media_session_id, consecutive_failures, IDLE_FAILURE_THRESHOLD
                        );
                    }
                    // Apr 29, 2026: an IDLE poll definitively ends the
                    // BUFFERING regime if there was one — receiver isn't
                    // buffering anymore, it's dead.
                    buffering_started_at = None;
                } else if is_buffering {
                    // Apr 30, 2026 (RGR): BUFFERING decision via the pure
                    // helper `evaluate_buffering_state`. The 3-way decision
                    // (Transient / InStartupWindow / EscalateToCleanup) is
                    // unit-tested at the boundary values; this match is just
                    // dispatch + logging.
                    let now = std::time::Instant::now();
                    let started = *buffering_started_at.get_or_insert(now);
                    let buffering_for_secs = now.duration_since(started).as_secs();
                    let stream_age_secs = Utc::now()
                        .signed_duration_since(started_at)
                        .num_seconds()
                        .max(0) as u64;
                    match evaluate_buffering_state(
                        buffering_for_secs,
                        stream_age_secs,
                        buffering_timeout_secs,
                        MIN_STREAM_AGE_FOR_RECAST_SECS,
                    ) {
                        BufferingDecision::EscalateToCleanup => {
                            tracing::warn!(
                                "cast_health_monitor: '{}' STALLED — BUFFERING for {}s (≥ {}s threshold, stream_age={}s); escalating to recast/cleanup path",
                                title_for_log, buffering_for_secs, buffering_timeout_secs, stream_age_secs
                            );
                            // Force cleanup gate to threshold so the
                            // PRE-CLEANUP log shows a legible "3" rather
                            // than an ever-growing count.
                            consecutive_failures = IDLE_FAILURE_THRESHOLD;
                            // Successful recast → BUFFERING again gets
                            // its own fresh timer.
                            buffering_started_at = None;
                        }
                        BufferingDecision::InStartupWindow => {
                            tracing::info!(
                                "cast_health_monitor: '{}' BUFFERING crossed threshold ({}s ≥ {}s) but stream still in startup window ({}s < {}s) — not escalating",
                                title_for_log, buffering_for_secs, buffering_timeout_secs,
                                stream_age_secs, MIN_STREAM_AGE_FOR_RECAST_SECS
                            );
                            buffering_started_at = None;
                        }
                        BufferingDecision::Transient => {
                            tracing::info!(
                                "cast_health_monitor: '{}' BUFFERING (transient — {}s elapsed, threshold {}s)",
                                title_for_log, buffering_for_secs, buffering_timeout_secs
                            );
                        }
                    }
                } else {
                    if consecutive_failures > 0 {
                        tracing::info!(
                            "cast_health_monitor: '{}' recovered: player_state={} (was failing {} polls)",
                            title_for_log, info.player_state, consecutive_failures
                        );
                    }
                    consecutive_failures = 0;
                    // Apr 29, 2026: receiver is healthy — clear any
                    // BUFFERING timer accumulated from prior poll(s).
                    buffering_started_at = None;
                    tracing::debug!(
                        "cast_health_monitor: '{}' player_state={} time={:.0}/{:.0}",
                        title_for_log,
                        info.player_state,
                        info.current_time,
                        info.duration
                    );

                    // === Periodic position save (Apr 15, 2026) ===
                    // Absolute source-timeline position = chromecast_time + ss_offset.
                    // Only save when:
                    //   (1) we have a positive Chromecast time (ignore the LOAD/BUFFERING transient),
                    //   (2) the delta since last save is ≥ POSITION_SAVE_INTERVAL_SECS
                    //       (keeps state.json writes to ~1 per 30 seconds instead of per 5s poll),
                    //   (3) the absolute position is meaningful (>30s in — matches the
                    //       auto-resume threshold in do_play), and
                    //   (4) the player is in a non-idle state (already guaranteed by the
                    //       outer `if !is_dead` branch we're in right now).
                    //
                    // save_position_smart handles completion internally: when the absolute
                    // position crosses HWM_CLEAR_FRACTION of duration or within
                    // HWM_CLEAR_TAIL_SECS of the end, it clears the entry so the next
                    // play starts fresh.
                    let absolute = info.current_time + ss_offset;
                    // Record the freshest non-idle position for the IDLE-cleanup
                    // HWM-clear decision (Apr 19, 2026). Only trust positive
                    // current_time readings — at LOAD, Chromecast briefly reports 0.
                    if info.current_time > 0.0 {
                        last_known_absolute = Some(absolute);
                        // Feed the scrubber's LIVE position every poll (≤5s),
                        // unthrottled + HWM-independent — this is what makes a
                        // backward seek stick instead of snapping to the HWM.
                        if let Some(t) = &title_snapshot {
                            let (carried_res, carried_codec) = carry_quality_label(&state, t);
                            *lock_recover(&state.live_position) = Some(LivePosition {
                                title: t.clone(),
                                abs_secs: absolute,
                                dur: 0.0,
                                // Chromecast path: cast_health_monitor owns liveness
                                // here, so there is no VLC stall to report.
                                stalled: false,
                                // A fresh position report means VLC is alive.
                                gone: false,
                                video_resolution: carried_res.clone(),
                                video_codec: carried_codec.clone(),
                            });
                        }
                    }
                    let duration_hint = duration_snapshot.or({
                        // info.duration is -1 for HLS live manifests (ENDLIST missing).
                        // Prefer CurrentStream.duration; fall back to info.duration only
                        // if positive.
                        if info.duration > 0.0 {
                            Some(info.duration)
                        } else {
                            None
                        }
                    });

                    // Apr 30, 2026 (RGR): position-save throttle via the
                    // pure helper. Pinned at the boundary by tests.
                    if should_save_position(
                        absolute,
                        last_saved_position,
                        POSITION_SAVE_INTERVAL_SECS,
                        30.0,
                    ) {
                        // Apr 15, 2026 sanity check: reject physically-impossible
                        // position jumps (stale Chromecast state surviving a spela
                        // restart, etc.). See `is_position_jump_suspicious` for
                        // threshold rationale.
                        let now_wall = std::time::Instant::now();
                        let delta_wall = last_save_wall
                            .map(|prev_wall| now_wall.duration_since(prev_wall).as_secs_f64())
                            .unwrap_or(0.0);
                        let delta_abs = absolute - last_saved_position;
                        let suspicious = is_position_jump_suspicious(delta_wall, delta_abs);

                        // Don't bother saving if we're already past the HWM_CLEAR
                        // threshold — save_position_smart would just clear the entry,
                        // which is fine, but avoids spurious "clearing" log spam.
                        let past_end = duration_hint
                            .map(|d| absolute >= d * HWM_CLEAR_FRACTION)
                            .unwrap_or(false);

                        if suspicious {
                            // 2026-07-07: RE-BASELINE, don't freeze. A one-time forward
                            // jump (a seek on the TV remote, a settled stale session, or
                            // a DMR current_time glitch) is legitimate once playback
                            // continues normally from the new point. The OLD code skipped
                            // the save WITHOUT advancing the baseline, so every subsequent
                            // poll stayed "suspicious" against the frozen baseline → this
                            // warning spammed every 5s AND no resume position was saved
                            // for ~JUMP seconds of playback (E01 2026-07-06: a +1187s jump
                            // froze saves + spammed for ~19 min). Accept the new reading as
                            // the baseline WITHOUT persisting this tick; the next tick
                            // validates ~1x progression and saves normally. Genuine ongoing
                            // instability keeps re-baselining and never persists garbage
                            // (a still-climbing position IS the real position by definition;
                            // a drop-back reads as a negative delta, which is never
                            // "suspicious", so the correct lower value saves immediately).
                            tracing::warn!(
                                "cast_health_monitor: large position jump for '{}': +{:.0}s in {:.0}s wall (ratio={:.1}x) — re-baselining (not persisting this tick)",
                                title_for_log,
                                delta_abs,
                                delta_wall,
                                delta_abs / delta_wall.max(0.001)
                            );
                            last_saved_position = absolute;
                            last_save_wall = Some(now_wall);
                        } else if !past_end {
                            let mut app_state = AppState::load(&state.state_dir);
                            let (key, saved) = app_state.save_position_smart(
                                imdb_id_snapshot.clone(),
                                title_snapshot.clone(),
                                absolute,
                                duration_hint,
                            );
                            if saved {
                                if let Err(e) = app_state.save(&state.state_dir) {
                                    tracing::warn!(
                                        "cast_health_monitor: failed to persist resume position for '{}': {}",
                                        key, e
                                    );
                                } else {
                                    tracing::debug!(
                                        "cast_health_monitor: saved resume position for '{}' at {:.0}s (chromecast+{:.0}s)",
                                        key, absolute, ss_offset
                                    );
                                    last_saved_position = absolute;
                                    last_save_wall = Some(now_wall);
                                }
                            }
                        }
                    }

                    // Apr 19, 2026: the percentage-based "end-of-episode" early-kill
                    // was removed here. It was amputating the final 8% of films
                    // (climax + resolution) because 92% threshold < credits start on
                    // modern features. Real end-of-stream is handled by the
                    // Chromecast IDLE path above (player_state transitions to IDLE
                    // at EOF, cleanup fires after IDLE_FAILURE_THRESHOLD polls) and
                    // the Reaper's duration-aware grace period. See Send Help
                    // incident Apr 19, 2026 — 113-min film killed at 1:43:54 with
                    // 8:42 of climax remaining.
                }
            }
            Ok(Err(e)) => {
                consecutive_failures += 1;
                tracing::warn!(
                    "cast_health_monitor: '{}' get_info failed: {} ({}/{} consecutive failures before cleanup)",
                    title_for_log, e, consecutive_failures, IDLE_FAILURE_THRESHOLD
                );
            }
            Err(e) => {
                tracing::error!(
                    "cast_health_monitor: '{}' spawn_blocking panic: {}, exiting monitor",
                    title_for_log,
                    e
                );
                return;
            }
        }

        if consecutive_failures >= IDLE_FAILURE_THRESHOLD {
            // Apr 25, 2026: auto-recast on first mid-stream IDLE batch.
            //
            // Old CrKey firmware occasionally drops its CAF session without
            // error after sustained high-bitrate playback — classic living-room TV
            // failure mode. Workers stay alive (ffmpeg keeps writing, webtorrent
            // keeps seeding); it's the receiver that needs a kick. One fresh
            // LOAD + seek to HWM recovers ~10-30 s later with no manual action.
            //
            // Guards (see `should_attempt_recast` doc):
            //   - exactly one recast per stream (infinite-loop protection)
            //   - stream must have played for ≥ MIN_STREAM_AGE_FOR_RECAST_SECS
            //     (startup LOAD failures don't recover from re-LOAD)
            //   - a usable HWM exists to seek to
            //
            // EOF is NOT a recast case: when `last_known_absolute` crossed
            // HWM_CLEAR_FRACTION we treat the IDLE as natural end and fall
            // through to the HWM-clear + cleanup path below. Recovering
            // "playback" of the credits is not useful and would just re-trigger
            // the same IDLE.
            let stream_age_secs = Utc::now()
                .signed_duration_since(started_at)
                .num_seconds()
                .max(0) as u64;
            // Apr 30, 2026 (RGR): natural-EOF detection via the pure
            // helper. Apr 19 incident-pin: 0.96 threshold (was 0.92,
            // killed Send Help mid-climax) is regression-tested.
            let is_natural_eof =
                is_natural_eof(duration_snapshot, last_known_absolute, HWM_CLEAR_FRACTION);
            let secs_since_last_recast = last_recast_at.map(|t| t.elapsed().as_secs());
            // Apr 29, 2026 PM: surface the cooldown-rejected case in logs.
            // Without this, when consecutive_failures hits the threshold but
            // should_attempt_recast returns false, we'd silently fall through
            // to cleanup with no breadcrumb showing WHY recast was skipped.
            if !is_natural_eof
                && !should_attempt_recast(
                    secs_since_last_recast,
                    stream_age_secs,
                    last_known_absolute.is_some(),
                    paused_seen_in_session,
                )
                && stream_age_secs >= MIN_STREAM_AGE_FOR_RECAST_SECS
                && last_known_absolute.is_some()
                && !paused_seen_in_session
            {
                tracing::warn!(
                    "cast_health_monitor: '{}' — recast SKIPPED (cooldown not satisfied: secs_since_last_recast={:?}, cooldown={}s) — falling through to cleanup",
                    title_for_log, secs_since_last_recast, RECAST_COOLDOWN_SECS
                );
            }
            // v3.4.2 — pause-gated recast: when the user has pressed pause
            // earlier in this session, the CrKey 1.56 receiver's Paused → IDLE
            // unload (after ~16 min of pause) must NOT trigger auto-recast.
            // The recast logic was designed for receiver-flake cases where
            // IDLE = wedge; pause-induced IDLE is the user's intent, not a
            // wedge. Skip recast + cleanup entirely; let the user manually
            // resume via TV remote or `spela play`. Reset consecutive_failures
            // so we don't re-fire this branch every poll.
            if paused_seen_in_session {
                tracing::info!(
                    "cast_health_monitor: '{}' IDLE-after-pause detected (Paused→IDLE pattern, CrKey 1.56 receiver-app unload). NOT auto-recasting — user pressed pause this session. Manually resume via TV remote or `spela play`.",
                    title_for_log
                );
                consecutive_failures = 0;
                sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
                continue;
            }
            if !is_natural_eof
                && should_attempt_recast(
                    secs_since_last_recast,
                    stream_age_secs,
                    last_known_absolute.is_some(),
                    paused_seen_in_session,
                )
            {
                let hwm = last_known_absolute.unwrap_or(last_saved_position);
                tracing::warn!(
                    "cast_health_monitor: '{}' — attempting auto-recast (attempt #{}, secs_since_last={:?}, cooldown={}s) at HWM={:.0}s ss_offset={:.0}s stream_age={}s",
                    title_for_log, recast_attempts + 1, secs_since_last_recast,
                    RECAST_COOLDOWN_SECS, hwm, ss_offset, stream_age_secs
                );
                match attempt_cast_recast(&state, &cast_name, hwm, ss_offset, duration_snapshot)
                    .await
                {
                    Ok(()) => {
                        tracing::info!(
                            "cast_health_monitor: '{}' — auto-recast LOAD+seek issued; resuming poll loop",
                            title_for_log
                        );
                        recast_attempts += 1;
                        last_recast_at = Some(std::time::Instant::now());
                        consecutive_failures = 0;
                        // Force a transition-log entry on the next poll (the
                        // state may still read IDLE for one more tick while
                        // the Chromecast processes the new LOAD).
                        prev_player_state_upper = None;
                        sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "cast_health_monitor: '{}' — auto-recast failed: {} — proceeding to cleanup",
                            title_for_log, e
                        );
                        // fall through to the normal cleanup path
                    }
                }
            }

            // Apr 25, 2026: pre-cleanup diagnostic dump. Records the load-bearing
            // in-memory state the monitor accumulated — without touching disk,
            // so it never racks up at a bad time. Pairs with idle_reason logging
            // to replace the old "something happened, we gave up" black box with
            // a replayable timeline. Stays at ERROR level so operators don't
            // have to raise verbosity to see it after an incident.
            tracing::error!(
                "cast_health_monitor: PRE-CLEANUP for '{}' — consecutive_failures={} recast_attempts={} stream_age={}s ss_offset={:.0}s last_known_absolute={:.0?} last_saved_position={:.1}s duration={:?} prev_state={:?}",
                title_for_log, consecutive_failures, recast_attempts, stream_age_secs,
                ss_offset, last_known_absolute, last_saved_position, duration_snapshot,
                prev_player_state_upper
            );

            tracing::error!(
                "cast_health_monitor: chromecast media session DEAD for '{}' ({} consecutive idle/error polls). Cleaning up workers.",
                title_for_log, consecutive_failures
            );
            // Apr 19, 2026: if the Chromecast went IDLE past HWM_CLEAR_FRACTION,
            // this was real EOF (not a mid-playback disconnect) — clear the
            // saved HWM so the next play of the same title starts fresh instead
            // of auto-resuming from the credits. Belt-and-suspenders against
            // the 30s save cadence leaving a stale 94%-ish HWM behind.
            // Apr 29, 2026: detect natural EOF here. We need this BEFORE
            // do_cleanup runs so we can fire the queue if the user lined
            // up a follow-up (e.g., next episode).
            let was_natural_eof = matches!(
                (duration_snapshot, last_known_absolute),
                (Some(dur), Some(abs_pos)) if dur > 0.0 && abs_pos >= dur * HWM_CLEAR_FRACTION
            );

            if let (Some(dur), Some(abs_pos)) = (duration_snapshot, last_known_absolute) {
                if dur > 0.0 && abs_pos >= dur * HWM_CLEAR_FRACTION {
                    let mut app_state = AppState::load(&state.state_dir);
                    let cleared =
                        app_state.reset_position(imdb_id_snapshot.clone(), title_snapshot.clone());
                    let _ = app_state.save(&state.state_dir);
                    tracing::info!(
                        "cast_health_monitor: Chromecast IDLE past {:.0}% ({:.0}/{:.0}s) — cleared resume HWM for '{}'",
                        HWM_CLEAR_FRACTION * 100.0, abs_pos, dur, cleared
                    );
                }
            }
            do_cleanup(&state);

            // Apr 29, 2026: queue auto-fire on natural EOF. After cleanup
            // (workers killed, HLS dir gone, current=None), pop the queue
            // front and self-call /play with its fields. Spawned as a
            // detached task so the monitor exits cleanly while the next
            // stream sets up. Only fires on NATURAL EOF — user-initiated
            // stops route through `handle_stop` which clears state.current,
            // breaking the monitor's `still_active` check before we get
            // here. So queue is preserved across user stops, not consumed.
            if was_natural_eof {
                let next = {
                    let mut app_state = AppState::load(&state.state_dir);
                    if app_state.queue.is_empty() {
                        None
                    } else {
                        let item = app_state.queue.remove(0);
                        let _ = app_state.save(&state.state_dir);
                        Some(item)
                    }
                };
                if let Some(item) = next {
                    let port = state.config.port;
                    let host = state.config.host.clone();
                    let title = item.title.clone();
                    tokio::spawn(async move {
                        // Wait briefly so cleanup completes (HLS dir gone,
                        // workers fully reaped) before the new play setup
                        // tries to write to the same paths.
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        // Apr 29, 2026 PM bug fix: spela binds to
                        // `config.host` (e.g. 192.168.1.10 on the server per its
                        // systemd unit) — NOT 0.0.0.0. Self-calling 127.0.0.1
                        // failed because the server isn't listening on
                        // loopback. Use the actual bind host. Fall back to
                        // 127.0.0.1 only when config.host is the wildcard
                        // 0.0.0.0 (then loopback IS in scope).
                        let host_for_self_call = if host.is_empty() || host == "0.0.0.0" {
                            "127.0.0.1".to_string()
                        } else {
                            host
                        };
                        let url = format!("http://{host_for_self_call}:{port}/play");
                        let body = serde_json::json!({
                            "magnet": item.magnet,
                            "title": item.title,
                            "show": item.show,
                            "season": item.season,
                            "episode": item.episode,
                            "imdb_id": item.imdb_id,
                            "file_index": item.file_index,
                            "cast_name": item.cast_name,
                            "target": item.target,
                            "poster_url": item.poster_url,
                            "quality": item.quality,
                            "size": item.size,
                            "smooth": item.smooth,
                        });
                        let client = reqwest::Client::new();
                        match client.post(&url).json(&body).send().await {
                            Ok(resp) => {
                                tracing::info!(
                                    "queue: auto-fired '{}' on natural EOF; status={}",
                                    title,
                                    resp.status()
                                );
                            }
                            Err(e) => {
                                tracing::warn!("queue: failed to auto-fire '{}': {}", title, e);
                            }
                        }
                    });
                }
            }
            return;
        }

        sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
    }
}

/// Tell a Chromecast to stop what it is playing. Best-effort and bounded: a device
/// that is gone must not hold up the teardown that follows.
///
/// `unless` is the caller's own playback token. The STOP may sit behind another
/// cast call for a while (they share one connection lock), and by the time it runs
/// a newer Play may own the TV. A STOP whose token has been cancelled by then is
/// dropped instead of stopping that newer playback.
async fn stop_receiver(
    state: &SharedState,
    device: String,
    unless: Option<tokio_util::sync::CancellationToken>,
) {
    let state_clone = state.clone();
    let stop = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        if unless.is_some_and(|token| token.is_cancelled()) {
            return;
        }
        if let Err(e) = cast.stop_cast(&device) {
            // "No active media session" is the normal answer when nothing is playing.
            tracing::debug!("stop: receiver STOP to '{}' not delivered: {}", device, e);
        }
    });
    if tokio::time::timeout(std::time::Duration::from_secs(CAST_STOP_WAIT_SECS), stop)
        .await
        .is_err()
    {
        tracing::warn!(
            "stop: the Chromecast did not confirm the STOP within {}s, carrying on",
            CAST_STOP_WAIT_SECS
        );
    }
}

async fn handle_stop(State(state): State<SharedState>) -> Json<Value> {
    // Cancel the play in flight, then give it a moment to let go of the transcoder
    // so the two do not fight over ffmpeg and the scratch directory.
    let cancel = state.playback.replace();
    let owner = state
        .playback
        .own(std::time::Duration::from_secs(STOP_GATE_WAIT_SECS))
        .await;
    if cancel.is_cancelled() {
        // A newer Play or Stop arrived while this one waited; the outcome is its.
        return cancelled_play();
    }
    if owner.is_none() {
        // Stop always answers. See `STOP_GATE_WAIT_SECS` for why tearing down under
        // a play that has not let go yet is safe.
        tracing::warn!(
            "stop: the play in flight did not let go within {}s, tearing down anyway",
            STOP_GATE_WAIT_SECS
        );
    }
    // 2026-07-04: STOP the Chromecast receiver FIRST, then tear down the
    // backend. Previously this only ran do_cleanup (kill ffmpeg + torrent),
    // so the Chromecast kept playing the already-buffered HLS after the user
    // hit Stop — the cast continued on the TV with no way to halt it from the
    // remote, and the SPA jumped to "Nothing playing" while the TV played on
    // (confusing: crashed? disconnected?). Sending the receiver a STOP makes
    // Stop mean stop, everywhere. Best-effort: even if the cast STOP fails
    // (device already gone), still tear down the backend.
    let device = get_current_device(&state);
    if !device.is_empty() {
        stop_receiver(&state, device, Some(cancel.clone())).await;
    }
    do_cleanup(&state);
    Json(json!({"status": "stopped"}))
}

async fn handle_status(State(state): State<SharedState>) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    // 2026-07-28: Open-in-VLC serves /vlc/stream directly (no CurrentStream), so
    // surface it here from the vlc_activity stamp (recent = VLC actively pulling).
    let vlc: Option<(String, Option<String>)> = {
        let g = lock_recover(&state.vlc_activity);
        g.as_ref()
            .filter(|(at, _, _)| at.elapsed() < std::time::Duration::from_secs(30))
            .map(|(_, t, i)| (t.clone(), i.clone()))
    };
    // 2026-09-06: the identity of the VLC stream spela STARTED, with no freshness
    // filter. `vlc_active` above answers "is VLC pulling bytes right now"; this
    // answers "what did we start", and conflating the two cost a whole episode.
    //
    // The bridge could only ever INHERIT identity: it captured it while
    // `vlc_active` was true and held it. A bridge started mid-episode — by the
    // 03:00 nightly, by a crash, by a manual restart — therefore had no way to
    // learn what was playing, because VLC buffers ahead and the 30s stamp had long
    // gone stale, leaving `/status` reporting a flat `idle` over a playing film.
    // Observed 2026-09-06: a restart at 11:05 mid-episode, then 35 minutes of
    // silence, no completion, and VLC left open at the end.
    //
    // The cell was already durable — set when the stream is served, cleared only
    // by `/vlc/gone`. Only the READ was throwing the identity away. Kept as
    // ADDITIVE fields so nothing that reads `status` or `vlc_active` changes
    // meaning.
    let vlc_known: Option<(String, Option<String>)> = {
        let g = lock_recover(&state.vlc_activity);
        g.as_ref().map(|(_, t, i)| (t.clone(), i.clone()))
    };
    match &app_state.current {
        None => match &vlc {
            Some((title, imdb)) => Json(json!({
                "status": "streaming", "target": "vlc",
                "vlc_active": true, "title": title, "imdb_id": imdb,
                "vlc_stream_title": title, "vlc_stream_imdb": imdb,
            })),
            None => match &vlc_known {
                Some((title, imdb)) => Json(json!({
                    "status": "idle",
                    "vlc_stream_title": title, "vlc_stream_imdb": imdb,
                })),
                None => Json(json!({"status": "idle"})),
            },
        },
        Some(current) => {
            // Liveness ground truth: ffmpeg is producing HLS segments
            // (or transcoded_aac.mp4 for the legacy CCR path) IFF the
            // user is actually watching something. The legacy check
            // `is_process_running(current.pid)` compared the librqbit
            // torrent ID (small u32 like 4/5/6) against the OS PID
            // space and "worked" only by coincidence — May 6, 2026
            // it reported `process_dead` while S05E06 was actively
            // streaming to Bedroom TV. Ruby's tool-loop saw the
            // false-dead status, narrated failure, retried, narrated
            // success, retried, looped 6× in 97 seconds. The torrent
            // engine handle is checked too as belt-and-suspenders so
            // the rare case of `current` lingering after a clean stop
            // (state file write race) doesn't claim "streaming" with
            // no torrent backing.
            let ffmpeg_alive = crate::torrent::any_spela_ffmpeg_alive();
            let torrent_alive = is_torrent_alive(&state, current.pid);
            let running = ffmpeg_alive && torrent_alive;
            Json(json!({
                "status": if running { "streaming" } else { "process_dead" },
                "current": current,
                "running": running,
                "ffmpeg_alive": ffmpeg_alive,
                "torrent_alive": torrent_alive,
                "vlc_active": vlc.is_some(),
            }))
        }
    }
}

/// Count aired episodes strictly after the caught-up HWM, EXCLUDING whole seasons
/// the user marked seen (the `seen_seasons` overlay) + specials (S0). `seasons` =
/// (season_no, ep_count) from TMDB; `last` = last-aired (season, ep). This is the
/// non-linear-aware replacement for `episodes_between`: a middle-seen gap (Fargo:
/// seen S2-5, not S1) is representable, which a single HWM can't.
fn unseen_after(
    watched: (u32, u32),
    last: (u32, u32),
    seasons: &[(u32, u32)],
    seen_seasons: &[u32],
) -> u32 {
    let mut n = 0;
    for &(s, cnt) in seasons {
        if s == 0 || seen_seasons.contains(&s) {
            continue;
        }
        for e in 1..=cnt {
            let ep = (s, e);
            if ep > watched && ep <= last {
                n += 1;
            }
        }
    }
    n
}

/// First aired episode after the HWM that isn't in a seen season — the next thing
/// to actually watch (skips the middle-seen seasons).
fn next_unwatched_skipping(
    watched: (u32, u32),
    last: (u32, u32),
    seasons: &[(u32, u32)],
    seen_seasons: &[u32],
) -> Option<(u32, u32)> {
    let mut secs: Vec<(u32, u32)> = seasons.iter().copied().filter(|(s, _)| *s != 0).collect();
    secs.sort_unstable();
    for (s, cnt) in secs {
        if seen_seasons.contains(&s) {
            continue;
        }
        for e in 1..=cnt {
            let ep = (s, e);
            if ep > watched && ep <= last {
                return Some(ep);
            }
        }
    }
    None
}

/// `GET /following` — followed-series tracker (slice 2b). For each show in
/// `following.json`, join TMDB air-dates with the `watched_through` baseline to
/// report new-episode count + the next unwatched episode + next air date. Sorted
/// most-new-first. Personal data (the follow-list) lives only on the spela host.
async fn handle_following(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);
    let (shows, total_new) = compute_following_shows(&state, &app).await;
    Json(json!({ "shows": shows, "total_new": total_new }))
}

/// A read-only handoff: metadata can load during playback without changing the
/// positional search list, starting another torrent, or touching VLC's playlist.
#[derive(Deserialize)]
struct UpNextParams {
    title: String,
    imdb_id: Option<String>,
}

fn same_series(id: Option<&str>, title: &str, other_id: Option<&str>, other: &str) -> bool {
    match (
        id.filter(|s| !s.is_empty()),
        other_id.filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => title.eq_ignore_ascii_case(other),
    }
}

async fn handle_up_next(
    State(state): State<SharedState>,
    Query(params): Query<UpNextParams>,
) -> Json<Value> {
    let canonical = ledger_title_for_release(&params.title);
    let (title, season, episode) = crate::search::parse_episode_markers(&canonical);
    let following = crate::following::load();
    let last_search = AppState::load_last_search(&state.state_dir);
    let mut identity = following
        .shows
        .iter()
        .find(|s| {
            same_series(
                params.imdb_id.as_deref(),
                &title,
                s.imdb_id.as_deref(),
                &s.title,
            )
        })
        .map(|s| (s.tmdb_id, s.imdb_id.clone(), s.title.clone()))
        .or_else(|| {
            last_search
                .as_ref()
                .and_then(|s| s.show.as_ref())
                .filter(|s| {
                    same_series(
                        params.imdb_id.as_deref(),
                        &title,
                        s.imdb_id.as_deref(),
                        &s.title,
                    )
                })
                .map(|s| (s.tmdb_id, s.imdb_id.clone(), s.title.clone()))
        });
    if identity.is_none() && season.is_some() && episode.is_some() {
        let meta = state
            .search_engine
            .title_meta(
                &title,
                true,
                false,
                None,
                params.imdb_id.as_deref().filter(|s| !s.is_empty()),
                None,
            )
            .await;
        if let Some(id) = meta["tmdb_id"].as_u64() {
            identity = Some((
                id,
                meta["imdb_id"].as_str().map(str::to_owned),
                meta["title"].as_str().unwrap_or(&title).to_string(),
            ));
        }
    }
    let mut next = Value::Null;
    if let (Some((id, imdb, name)), Some(s), Some(e)) = (&identity, season, episode) {
        if let Some(st) = state.search_engine.tv_status(*id).await {
            if let Some((ls, le, _, _)) = st.last_aired {
                if let Some((ns, ne)) = next_unwatched_skipping((s, e), (ls, le), &st.seasons, &[])
                {
                    let (episode_name, _) = state
                        .search_engine
                        .episode_air(*id, imdb.as_deref(), name, ns, ne)
                        .await;
                    let marker = crate::following::fmt_se(ns, ne);
                    prepare_play(&state, format!("{name} {marker}"), true);
                    next = json!({"title":name, "query":format!("{name} {marker}"),
                        "episode_label":marker, "name":episode_name, "poster_url":st.poster_url});
                }
            }
        }
    }
    let app = AppState::load(&state.state_dir);
    let (shows, _) = compute_following_shows(&state, &app).await;
    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let mut alternatives = Vec::new();
    for show in shows {
        let name = show["title"].as_str().unwrap_or("");
        if identity
            .as_ref()
            .is_some_and(|(id, _, _)| show["tmdb_id"].as_u64() == Some(*id))
        {
            continue;
        }
        let Some(followed) = following
            .shows
            .iter()
            .find(|f| Some(f.tmdb_id) == show["tmdb_id"].as_u64())
        else {
            continue;
        };
        let recent = app
            .watched
            .iter()
            .filter(|w| {
                !w.seed
                    && same_series(
                        followed.imdb_id.as_deref(),
                        &followed.title,
                        w.imdb_id.as_deref(),
                        w.show.as_deref().unwrap_or(&w.title),
                    )
            })
            .map(|w| w.watched_at)
            .chain(
                app.in_progress
                    .values()
                    .filter(|w| {
                        same_series(
                            followed.imdb_id.as_deref(),
                            &followed.title,
                            w.imdb_id.as_deref(),
                            w.show.as_deref().unwrap_or(&w.title),
                        )
                    })
                    .map(|w| w.updated_at),
            )
            .max();
        let Some(recent) = recent.filter(|t| *t >= cutoff) else {
            continue;
        };
        let Some(marker) = show["next_unwatched"].as_str() else {
            continue;
        };
        alternatives.push((recent, json!({"title":name, "query":format!("{name} {marker}"),
            "episode_label":marker, "name":show["next_unwatched_name"], "poster_url":show["poster_url"]})));
    }
    alternatives.sort_by(|a, b| b.0.cmp(&a.0));
    Json(
        json!({"next":next, "alternatives":alternatives.into_iter().take(3).map(|(_,v)| v).collect::<Vec<_>>()}),
    )
}

#[derive(Deserialize)]
struct ShowProgressParams {
    tmdb_id: u64,
    title: String,
    imdb_id: Option<String>,
    season: Option<u32>,
    episode: Option<u32>,
}

/// Where the viewer is in one show, from the ledger and the unfinished plays.
struct ShowProgress {
    episode_watched: bool,
    whole_show: bool,
    watched_through: Option<(u32, u32)>,
    /// First aired episode after the furthest watched one.
    next: Option<(u32, u32)>,
    /// An unfinished episode past the furthest watched one, with percent played.
    resume: Option<((u32, u32), Option<u64>)>,
}

fn show_progress(
    app: &AppState,
    imdb_id: Option<&str>,
    title: &str,
    shown: Option<(u32, u32)>,
    last_aired: Option<(u32, u32)>,
    seasons: &[(u32, u32)],
    seen_seasons: &[u32],
) -> ShowProgress {
    let watched_through = app.derive_watched_through(imdb_id, title);
    let next = watched_through
        .zip(last_aired)
        .and_then(|(w, last)| next_unwatched_skipping(w, last, seasons, seen_seasons));
    let resume = app
        .in_progress_list()
        .iter()
        .filter(|e| {
            same_series(
                imdb_id,
                &crate::search::clean_title_for_tmdb(title),
                e.imdb_id.as_deref(),
                &crate::search::clean_title_for_tmdb(e.show.as_deref().unwrap_or(&e.title)),
            ) && !continue_entry_is_watched(app, e)
        })
        .filter_map(|e| {
            let pct = e
                .duration
                .filter(|d| *d > 0.0)
                .map(|d| (e.position / d * 100.0).clamp(0.0, 100.0).round() as u64);
            Some(((e.season?, e.episode?), pct))
        })
        .filter(|(se, _)| watched_through.is_none_or(|w| *se > w))
        .max_by_key(|(se, _)| *se);
    ShowProgress {
        episode_watched: shown.is_some_and(|se| app.has_watched_episode(imdb_id, title, se)),
        whole_show: app.has_whole_show_mark(imdb_id, title),
        watched_through,
        next,
        resume,
    }
}

/// `GET /show-progress` — what the search card of a series needs: is the shown episode
/// watched, and which one comes next for this viewer. Read-only; starts nothing.
async fn handle_show_progress(
    State(state): State<SharedState>,
    Query(params): Query<ShowProgressParams>,
) -> Json<Value> {
    let status = state.search_engine.tv_status(params.tmdb_id).await;
    let (last_aired, seasons) = match &status {
        Some(st) => (
            st.last_aired.as_ref().map(|(s, e, _, _)| (*s, *e)),
            st.seasons.as_slice(),
        ),
        None => (None, &[][..]),
    };
    let seen_seasons = crate::following::load()
        .shows
        .into_iter()
        .find(|s| s.tmdb_id == params.tmdb_id)
        .map(|s| s.seen_seasons)
        .unwrap_or_default();
    let app = AppState::load(&state.state_dir);
    let p = show_progress(
        &app,
        params.imdb_id.as_deref(),
        &params.title,
        params.season.zip(params.episode),
        last_aired,
        seasons,
        &seen_seasons,
    );
    let next_name = match p.next {
        Some((s, e)) => {
            state
                .search_engine
                .episode_air(
                    params.tmdb_id,
                    params.imdb_id.as_deref(),
                    &params.title,
                    s,
                    e,
                )
                .await
                .0
        }
        None => String::new(),
    };
    let label = |(s, e): (u32, u32)| crate::following::fmt_se(s, e);
    Json(json!({
        "episode_watched": p.episode_watched,
        "whole_show": p.whole_show,
        "watched_through": p.watched_through.map(label),
        "next": p.next.map(|se| json!({"episode": label(se), "name": next_name})),
        "resume": p.resume.map(|(se, pct)| json!({"episode": label(se), "pct": pct})),
    }))
}

/// Shared New-Episodes derivation for `/following` and the unified `/queue`.
/// Returns (per-show JSON, most-new-first, total new-episode count). Progress
/// DERIVES from the ledger (`app`), never a stored field.
async fn compute_following_shows(state: &SharedState, app: &AppState) -> (Vec<Value>, u32) {
    let following = crate::following::load();
    let mut shows = Vec::new();
    let mut total_new: u32 = 0;
    for show in &following.shows {
        let watched_opt = app.derive_watched_through(show.imdb_id.as_deref(), &show.title);
        let watched = watched_opt.unwrap_or((0, 0));
        let Some(st) = state
            .search_engine
            .tv_status_sources(
                show.tmdb_id,
                crate::search::SourceCheckMode::Home,
                watched,
                &show.seen_seasons,
            )
            .await
        else {
            continue;
        };
        let (new_count, next_se) = match st.last_aired {
            Some((ls, le, _, _)) => {
                let nc = unseen_after(watched, (ls, le), &st.seasons, &show.seen_seasons);
                let ns = if nc > 0 {
                    next_unwatched_skipping(watched, (ls, le), &st.seasons, &show.seen_seasons)
                } else {
                    None
                };
                (nc, ns)
            }
            None => (0, None),
        };
        total_new += new_count;
        // Next-unwatched episode's title + air date. The show payload only carries
        // last/next AIRED, not an arbitrary earlier episode, so this is a separate
        // lookup — but it goes through the TVmaze-corrected door, NOT raw TMDB. Raw
        // TMDB lags the platform drop about a day, which made this page and the search
        // it opens disagree about the same episode.
        let (nu_name, nu_air) = match next_se {
            Some((s, e)) => {
                state
                    .search_engine
                    .episode_air(show.tmdb_id, show.imdb_id.as_deref(), &show.title, s, e)
                    .await
            }
            None => (String::new(), String::new()),
        };
        let next_air = st
            .next_episode
            .as_ref()
            .map(|(s, e, _, a)| json!({ "se": crate::following::fmt_se(*s, *e), "air_date": a }));
        shows.push(json!({
            "title": if st.name.is_empty() { show.title.clone() } else { st.name },
            "tmdb_id": show.tmdb_id,
            "poster_url": st.poster_url,
            "backdrop_url": st.backdrop_url,
            "status": st.status,
            "watched_through": watched_opt.map(|(s, e)| crate::following::fmt_se(s, e)),
            "new_count": new_count,
            "next_unwatched": next_se.map(|(s, e)| crate::following::fmt_se(s, e)),
            "next_unwatched_season": next_se.map(|(s, _)| s),
            "next_unwatched_episode": next_se.map(|(_, e)| e),
            "next_unwatched_name": (!nu_name.is_empty()).then_some(nu_name),
            "next_unwatched_air": (!nu_air.is_empty()).then_some(nu_air),
            "next_air": next_air,
            "source_wait": st.source_wait,
            // For the per-season "seen" toggles UI: the show's real season numbers
            // (specials/S0 dropped) + which ones are marked seen.
            "season_numbers": st.seasons.iter().filter(|(s, _)| *s != 0).map(|(s, _)| *s).collect::<Vec<u32>>(),
            "seen_seasons": show.seen_seasons.clone(),
            "last_watched": app
                .last_watched_at(show.imdb_id.as_deref(), &show.title)
                .map(|t| t.timestamp()),
        }));
    }
    // Most new first; ties keep TMDB/insertion order.
    shows.sort_by(|a, b| {
        b["new_count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["new_count"].as_u64().unwrap_or(0))
    });
    (shows, total_new)
}

/// `GET /home` — the unified "what do I watch now" home surface (roadmap slice 7).
/// Three priority-ordered sections (the UI stacks them Continue → New Episodes →
/// Recommended): Continue (in-progress plays), New Episodes (followed shows with
/// aired-but-unwatched episodes), Recommended (harness-curated picks). Recommended
/// is de-duped against the two sections above + already-seen, so the queue never
/// repeats a title. (Distinct from `/queue`, which is the play-FIFO auto-fire list.)
/// Per-show, keep only the FURTHEST (season, episode) in-progress entry for the
/// Continue rail. A single stray `/status.title` (a transient wrong-SxxExx resolve)
/// can write a duplicate entry for a LOWER, already-watched episode of a show you're
/// deep into — the "Silo S01E01 vs S03E04" bug (2026-08-04) where the stale lower
/// one shadowed the real one (it was newer). A watched-through episode isn't
/// "Continue". Movies (no season/episode) are distinct per title and all retained.
/// Order is preserved.
fn dedup_continue_furthest(entries: Vec<InProgressEntry>) -> Vec<InProgressEntry> {
    fn show_key(e: &InProgressEntry) -> String {
        e.imdb_id.clone().unwrap_or_else(|| {
            crate::search::clean_title_for_tmdb(e.show.as_deref().unwrap_or(&e.title))
        })
    }
    let mut furthest: std::collections::HashMap<String, (u32, u32)> =
        std::collections::HashMap::new();
    for e in &entries {
        if let (Some(s), Some(ep)) = (e.season, e.episode) {
            let slot = furthest.entry(show_key(e)).or_insert((0, 0));
            if (s, ep) > *slot {
                *slot = (s, ep);
            }
        }
    }
    entries
        .into_iter()
        .filter(|e| match (e.season, e.episode) {
            (Some(s), Some(ep)) => furthest.get(&show_key(e)).is_none_or(|f| (s, ep) >= *f),
            _ => true,
        })
        .collect()
}

/// Pure decision for Tier B boot auto-resume (graceful restart): given the
/// persisted interrupted stream + the current time + the `SPELA_NO_RESUME` flag,
/// return `Some(device)` to re-cast to, or `None` to skip. Scoped to Chromecast
/// (Open-in-VLC sets no `CurrentStream`; browser-direct hls.js self-recovers), a
/// non-empty device+magnet, and recent streams (≤ 3 h — so a boot hours later
/// doesn't blast a stale cast onto the TV). `target` is `"chromecast:<device>"`.
fn boot_resume_device(
    prev: &CurrentStream,
    now: chrono::DateTime<chrono::Utc>,
    no_resume: bool,
) -> Option<String> {
    if no_resume {
        return None;
    }
    let mut parts = prev.target.splitn(2, ':');
    let kind = parts.next().unwrap_or("");
    let device = parts.next().unwrap_or("").to_string();
    if kind != "chromecast" || device.is_empty() || prev.magnet.is_empty() {
        return None;
    }
    let age = now.signed_duration_since(prev.started_at);
    if age.num_minutes() > 180 || age.num_seconds() < 0 {
        return None;
    }
    Some(device)
}

// Completion and resume storage have different purposes. Keep the saved place
// available for explicit replay, but do not advertise a watched item as unfinished.
fn continue_entry_is_watched(app: &AppState, e: &InProgressEntry) -> bool {
    let (_, season, episode) = crate::search::parse_episode_markers(&e.title);
    let title = crate::search::clean_title_for_tmdb(&e.title).to_lowercase();
    app.watched.iter().any(|w| {
        if w.key == e.key {
            return true;
        }
        let (_, ws, we) = crate::search::parse_episode_markers(&w.title);
        // Historical VLC identities could change when an unrelated search ran.
        // Exact show + episode reconciles those aliases; never use show-level
        // "has_seen", which would hide every subsequent episode.
        season.is_some()
            && episode.is_some()
            && (season, episode) == (ws, we)
            && crate::search::clean_title_for_tmdb(&w.title).to_lowercase() == title
    })
}

/// The series watched last comes first; those never watched here keep their order, after the rest.
fn most_recently_watched_first(shows: &mut [Value]) {
    shows.sort_by_key(|s| std::cmp::Reverse(s["last_watched"].as_i64()));
}

async fn handle_home(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);

    // New Episodes first — so a Continue episode that IS a followed show's
    // next-unwatched folds into its New-Episodes row (a subtle partway indicator)
    // instead of appearing as a duplicate Continue entry.
    let (all_following, total_new) = compute_following_shows(&state, &app).await;
    // Coming Soon — caught-up followed shows whose NEXT episode airs in the future
    // (TMDB `next_episode_to_air`, carried as `next_air`). These have new_count==0, so
    // they're filtered out of New Episodes below; without this a show you're caught up
    // on (e.g. Silo waiting on tomorrow's episode) appears NOWHERE on the landing page.
    // Soonest air first.
    let today = chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Stockholm)
        .format("%Y-%m-%d")
        .to_string();
    let mut upcoming: Vec<Value> = all_following
        .iter()
        .filter(|s| s["new_count"].as_u64().unwrap_or(0) == 0)
        .filter(|s| {
            s.get("next_air")
                .and_then(|na| na.get("air_date"))
                .and_then(|a| a.as_str())
                .is_some_and(|air| air >= today.as_str() || s["source_wait"].is_string())
        })
        .cloned()
        .collect();
    upcoming.sort_by(|a, b| {
        a["next_air"]["air_date"]
            .as_str()
            .unwrap_or("")
            .cmp(b["next_air"]["air_date"].as_str().unwrap_or(""))
    });
    let mut new_eps: Vec<Value> = all_following
        .into_iter()
        .filter(|s| s["new_count"].as_u64().unwrap_or(0) > 0)
        .collect();
    most_recently_watched_first(&mut new_eps);

    // Continue — in-progress plays, most-recently-advanced first, with a percent.
    // A match against a New-Episodes next-unwatched folds in (annotate + skip);
    // everything else (movies, non-followed, older episodes) stays a Continue row.
    let mut cont: Vec<Value> = Vec::new();
    for e in dedup_continue_furthest(
        app.in_progress_list()
            .into_iter()
            .filter(|e| !continue_entry_is_watched(&app, e))
            .collect(),
    ) {
        let pct = match e.duration {
            Some(d) if d > 0.0 => Some(((e.position / d) * 100.0).clamp(0.0, 100.0).round() as u64),
            _ => None,
        };
        // season/episode/show are populated at the source (save_position_smart parses
        // them from the title for VLC plays), so the fold reads the struct fields.
        let e_title = crate::search::clean_title_for_tmdb(e.show.as_deref().unwrap_or(&e.title))
            .to_lowercase();
        let matched = if e.season.is_some() && e.episode.is_some() {
            new_eps.iter_mut().find(|r| {
                r["next_unwatched_season"].as_u64() == e.season.map(|v| v as u64)
                    && r["next_unwatched_episode"].as_u64() == e.episode.map(|v| v as u64)
                    && r["title"]
                        .as_str()
                        .map(|t| crate::search::clean_title_for_tmdb(t).to_lowercase())
                        == Some(e_title.clone())
            })
        } else {
            None
        };
        if let Some(row) = matched {
            if let Some(p) = pct {
                row["partway"] = json!(p);
            }
            continue;
        }
        cont.push(json!({
            "key": e.key,
            "title": e.title,
            "show": e.show,
            "imdb_id": e.imdb_id,
            "season": e.season,
            "episode": e.episode,
            "position": e.position,
            "duration": e.duration,
            "pct": pct,
            "poster_url": e.poster_url,
        }));
    }

    for (query, is_tv) in first_on_home(&cont, &new_eps) {
        prepare_play(&state, query, is_tv);
    }

    // Recommended — harness picks minus already-seen and minus anything already
    // surfaced above (so the queue never repeats a title across sections).
    let recs = crate::recommendations::load();
    let gen_at = recs.generated_at;
    let cont_titles: std::collections::HashSet<String> = app
        .in_progress
        .values()
        .map(|e| crate::search::clean_title_for_tmdb(e.show.as_deref().unwrap_or(&e.title)))
        .collect();
    let ne_titles: std::collections::HashSet<String> = new_eps
        .iter()
        .filter_map(|s| s["title"].as_str().map(crate::search::clean_title_for_tmdb))
        .collect();
    let recommended: Vec<Value> = recs
        .picks
        .into_iter()
        .filter(|p| {
            let ct = crate::search::clean_title_for_tmdb(&p.title);
            !app.has_seen(p.imdb_id.as_deref(), &p.title)
                && !cont_titles.contains(&ct)
                && !ne_titles.contains(&ct)
        })
        .map(|p| {
            json!({
                "title": p.title,
                "media_type": p.media_type,
                "tmdb_id": p.tmdb_id,
                "imdb_id": p.imdb_id,
                "year": p.year,
                "rt_score": p.rt_score,
                "why": p.why,
                "poster_url": p.poster_url,
            })
        })
        .collect();

    Json(json!({
        "continue": cont,
        "new_episodes": new_eps,
        "upcoming": upcoming,
        "total_new": total_new,
        "recommended": recommended,
        "recommended_generated_at": gen_at,
    }))
}

/// `GET /recommendations` — the harness-curated picks, minus already-seen titles
/// (a pick written before Fredrik watched it drops off on its own).
async fn handle_recommendations(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);
    let recs = crate::recommendations::load();
    let picks: Vec<&crate::recommendations::RecEntry> = recs
        .picks
        .iter()
        .filter(|p| !app.has_seen(p.imdb_id.as_deref(), &p.title))
        .collect();
    let mut picks = serde_json::to_value(&picks).unwrap_or_else(|_| json!([]));
    if let Some(arr) = picks.as_array_mut() {
        attach_cached_scores(arr, None, &load_title_meta_cache());
    }
    Json(json!({
        "picks": picks,
        "generated_at": recs.generated_at,
        "generated_by": recs.generated_by,
    }))
}

#[derive(Deserialize)]
struct SetRecommendationsRequest {
    picks: Vec<crate::recommendations::RecEntry>,
    #[serde(default)]
    generated_by: Option<String>,
}

/// `POST /recommendations` — the LLM harness (Claude/CC in Phase 1; a swappable
/// autonomous harness later) writes the full ranked pick list. Replace semantics:
/// curation is a whole-list judgement. Capped so a runaway harness can't bloat the
/// store.
async fn handle_recommendations_set(Json(req): Json<SetRecommendationsRequest>) -> Json<Value> {
    let mut picks = req.picks;
    picks.truncate(100);
    match crate::recommendations::set_picks(picks, req.generated_by) {
        Ok(n) => Json(json!({ "ok": true, "count": n })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[derive(Deserialize)]
struct SeenSeasonsRequest {
    tmdb_id: u64,
    #[serde(default)]
    seasons: Vec<u32>,
}

/// `POST /following/seen-seasons` {tmdb_id, seasons:[...]} — set the whole-seasons-
/// seen overlay for a followed show (replace semantics; the UI sends the full
/// checked set). Lets a non-linear history (seen S2-5, not S1) be represented so
/// the New-Episodes count reflects only genuinely-unseen episodes.
async fn handle_following_seen_seasons(Json(req): Json<SeenSeasonsRequest>) -> Json<Value> {
    let ok = crate::following::set_seen_seasons(req.tmdb_id, req.seasons);
    Json(json!({ "ok": ok }))
}

#[derive(Deserialize)]
struct FollowingMarkRequest {
    /// Explicit episode by tmdb_id (the web-remote ✓ button uses this).
    tmdb_id: Option<u64>,
    season: Option<u32>,
    episode: Option<u32>,
    /// Raw stream/playlist title ("House of the Dragon S03E06") — spela parses the
    /// SxxExx + show name itself (via `parse_episode_markers`) and advances the
    /// matching followed show. The VLC-completion watcher uses this: it observes
    /// playhead ≥90% but only knows the title spela put in the `.m3u`.
    stream_title: Option<String>,
}

/// `POST /following/mark` — mark a followed episode watched. Two shapes:
///   • `{tmdb_id, season, episode}` — the web-remote ✓ (exact episode).
///   • `{stream_title}` — the VLC watcher; spela parses SxxExx + title itself.
/// Records that episode into the watch-ledger (the single source of truth); the
/// follow view then DERIVES `watched_through` from it. For a view spela can't see
/// (phone / friend's TV / VLC). Ledger dedup makes a re-mark idempotent.
async fn handle_following_mark(
    State(state): State<SharedState>,
    Json(req): Json<FollowingMarkRequest>,
) -> Json<Value> {
    // Marking a followed episode watched is now just a LEDGER append — the follow
    // view derives `watched_through` from the ledger — so this records the episode
    // exactly like a completion, and New Episodes recomputes. (Was: a separate
    // write into following.json's watched_through, the store we've since retired.)
    let mut app = AppState::load(&state.state_dir);
    let ok = if let (Some(id), Some(s), Some(e)) = (req.tmdb_id, req.season, req.episode) {
        // Resolve the followed show's title + imdb so the ledger entry lands on the
        // same identity `derive_watched_through` joins on.
        let following = crate::following::load();
        match following.shows.iter().find(|sh| sh.tmdb_id == id) {
            Some(sh) => {
                let title = format!("{} {}", sh.title, crate::following::fmt_se(s, e));
                app.mark_watched_auto(sh.imdb_id.clone(), title)
            }
            None => false,
        }
    } else if let Some(t) = req.stream_title.as_deref() {
        let (_show, s, e) = crate::search::parse_episode_markers(t);
        match (s, e) {
            (Some(_), Some(_)) => app.mark_watched_auto(None, t.to_string()),
            _ => false,
        }
    } else {
        false
    };
    if ok {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({ "ok": ok }))
}

#[derive(Deserialize)]
struct FollowingAddRequest {
    tmdb_id: u64,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// `POST /following/add` {tmdb_id, imdb_id?, title} — follow a show (MEMBERSHIP
/// only). Progress derives from the ledger, so a previously-watched show shows the
/// correct new-count immediately; a fresh one shows all aired episodes as new.
async fn handle_following_add(Json(req): Json<FollowingAddRequest>) -> Json<Value> {
    let title = req.title.unwrap_or_default();
    let ok = crate::following::add_show(&title, req.tmdb_id, req.imdb_id);
    Json(json!({ "ok": ok }))
}

#[derive(Deserialize)]
struct FollowingRemoveRequest {
    tmdb_id: u64,
}

/// `POST /following/remove` {tmdb_id} — unfollow. MEMBERSHIP only; the ledger (and
/// thus all watched progress) is untouched, so re-following resumes where he left
/// off (the whole point of the single-source-of-truth refactor).
async fn handle_following_remove(Json(req): Json<FollowingRemoveRequest>) -> Json<Value> {
    let ok = crate::following::remove_show(req.tmdb_id);
    Json(json!({ "ok": ok }))
}

#[derive(Deserialize)]
struct ContinueRemoveRequest {
    key: String,
}

/// `POST /continue/remove` {key} — dismiss a Continue-rail entry (a stray or
/// mislabelled watch, e.g. a VLC source whose result name carried the wrong
/// SxxExx). Removes the in-progress row + its resume HWM, then persists.
async fn handle_continue_remove(
    State(state): State<SharedState>,
    Json(req): Json<ContinueRemoveRequest>,
) -> Json<Value> {
    let mut app_state = AppState::load(&state.state_dir);
    let ok = app_state.remove_in_progress(&req.key);
    let _ = app_state.save(&state.state_dir);
    Json(json!({ "ok": ok }))
}

#[derive(Deserialize)]
struct SetResumeRequest {
    imdb_id: Option<String>,
    title: Option<String>,
    seconds: f64,
    duration: Option<f64>,
    /// True when the VLC bridge sees the CLOCK standing still while VLC still calls
    /// itself "playing" — a starved stream. VLC's own state field cannot be trusted for
    /// this, so the bridge derives it from clock advancement and reports it here.
    #[serde(default)]
    stalled: bool,
    /// What VLC's own decoder reports, e.g. `"1920x872"` and `"hevc"`. Optional so
    /// an older bridge keeps working — it simply reports no label.
    #[serde(default)]
    video_resolution: Option<String>,
    #[serde(default)]
    video_codec: Option<String>,
}

/// `POST /position` {imdb_id, title, seconds, duration} — set the resume high-water
/// mark from an EXTERNAL playhead. The VLC-completion watcher POSTs VLC's live
/// position every poll (Open-in-VLC byte-serves, so spela can't see the playhead
/// itself). Routes straight through `save_position_smart`, so it lands on the SAME
/// key the web/phone play reads (cross-device resume), keeps HWM max-semantics, AND
/// triggers completion at ≥HWM_CLEAR_FRACTION (clears resume + marks watched +
/// advances the followed show). So a mid-episode VLC quit now auto-resumes on the
/// phone, and a finished VLC watch auto-marks — the same as a Chromecast play.
async fn handle_position(
    State(state): State<SharedState>,
    Json(req): Json<SetResumeRequest>,
) -> Json<Value> {
    let mut app = AppState::load(&state.state_dir);
    let (key, changed) = app.save_position_smart(
        req.imdb_id.clone(),
        req.title.clone(),
        req.seconds,
        req.duration,
    );
    // Completion records progress; advancing is an explicit viewer action.
    // Queuing VLC's next item here bypassed the remote's end-of-playback offer.
    if changed {
        let _ = app.save(&state.state_dir);
    }
    // 2026-08-04: the Mac-side VLC watcher POSTs VLC's true playhead here every
    // poll. Mirror it into the live cell (non-max, unlike the HWM) so the
    // web-remote VLC scrubber shows the ACTUAL position + can reflect a rewind —
    // and carry duration for the scrubber's max. Title-keyed to the watcher's
    // /status-derived title, which `/api/position` queries with (same source).
    if let Some(t) = req.title.clone() {
        *lock_recover(&state.live_position) = Some(LivePosition {
            title: t,
            abs_secs: req.seconds,
            dur: req.duration.unwrap_or(0.0),
            stalled: req.stalled,
            // A position report IS liveness; only POST /vlc/gone sets this.
            gone: false,
            video_resolution: req.video_resolution.clone(),
            video_codec: req.video_codec.clone(),
        });
    }
    Json(json!({ "ok": changed, "key": key }))
}

/// 2026-07-04: live warmup progress for the web remote's loading screen.
/// Reports second-by-second phase + metrics while `do_play` is mid-setup.
/// Returns `{"active": false}` when nothing is warming up (the SPA then falls
/// through to its normal `/status`-driven now-playing view).
///
/// Phase is INFERRED from live state (torrent progress + HLS segment count)
/// rather than mutated into `Warmup` by do_play — this keeps the do_play surface
/// to a single `begin_warmup` call per source path (no scattered phase writes).
async fn handle_progress(State(state): State<SharedState>) -> Json<Value> {
    let warm = lock_recover(&state.warmup).clone();
    // The source walk's "source 2 did not deliver, trying source 3". Reported even
    // when nothing is warming: between two sources there is a gap of up to half a
    // minute with no warm-up published, and that gap is when the line matters.
    let note = lock_recover(&state.playback.note).clone();
    let Some(w) = warm else {
        return Json(json!({ "active": false, "note": note }));
    };
    // FRESH segments only — one written since this warmup began. Ignoring stale
    // leftovers keeps the download phase from being mislabeled "transcoding"
    // (a 0%-downloaded torrent has produced nothing yet).
    //
    // 2026-08-31: count `.m4s` as well as `.ts`. The browser HEVC pass-through
    // writes `.m4s`, so a `.ts`-only count reported "0 segments ready" for the
    // entire warmup of every x265 play — the loading panel looked frozen while
    // the transcode was in fact racing ahead, and the phase inference below fell
    // through to "transcoding" with nothing to show. Matches count_hls_segments,
    // which has covered both extensions since the pass-through path landed.
    let segments = std::fs::read_dir(&w.hls_dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .is_some_and(|x| x == "ts" || x == "m4s")
                })
                .filter(|e| {
                    e.metadata()
                        .and_then(|m| m.modified())
                        .map(|mt| mt >= w.started_wall)
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);
    let tp = w
        .torrent_id
        .and_then(|id| state.torrent_engine.progress(id));

    let torrent_json = tp.as_ref().map(|p| {
        let percent = if p.bytes_total > 0 {
            (p.bytes_downloaded as f64 / p.bytes_total as f64 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        json!({
            "percent": percent,
            "downloaded": p.bytes_downloaded,
            "total": p.bytes_total,
            "speed_bps": p.speed_bps,
            "peers": p.peers_connected,
            "finished": p.finished,
        })
    });

    // Phase inference:
    //   segments already writing → transcode/pre-buffer phase (nearly ready)
    //   torrent has peers/bytes  → downloading
    //   torrent present, nothing yet → connecting
    //   no torrent (Local Bypass), no segments → transcode spinning up
    let phase = if segments > 0 {
        "transcoding"
    } else if tp
        .as_ref()
        .map(|p| p.bytes_downloaded > 0 || p.peers_connected > 0)
        .unwrap_or(false)
    {
        "downloading"
    } else if w.torrent_id.is_some() {
        "connecting"
    } else {
        "transcoding"
    };

    Json(json!({
        "active": true,
        "phase": phase,
        "title": w.title,
        "segments": segments,
        "torrent": torrent_json,
        "elapsed_secs": w.started_at.elapsed().as_secs(),
        "note": note,
    }))
}

async fn handle_pause(State(state): State<SharedState>) -> Json<Value> {
    let device = get_current_device(&state);
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.pause(&device)
    })
    .await;
    cast_result_to_json(result)
}

async fn handle_resume(State(state): State<SharedState>) -> Json<Value> {
    let device = get_current_device(&state);
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.resume(&device)
    })
    .await;
    cast_result_to_json(result)
}

async fn handle_seek(
    State(state): State<SharedState>,
    Json(req): Json<SeekRequest>,
) -> Json<Value> {
    // v3.4.3 — `t` / `seconds` is ABSOLUTE EPISODE POSITION (not
    // stream-relative). Omit both fields to resume from the saved HWM
    // (cast_health_monitor's last position-save for this stream). See
    // `compute_cast_seek_target` doc for the full semantics + the
    // pre-v3.4.3 wart that motivated the change.
    let app_state = AppState::load(&state.state_dir);
    let current = match &app_state.current {
        Some(c) => c.clone(),
        None => {
            return Json(json!({
                "error": "No active stream to seek. Start a play first with `spela play <N>`."
            }))
        }
    };

    let absolute_pos = match req.t.or(req.seconds) {
        Some(p) => p,
        None => {
            // No-arg case: resume from saved HWM. `get_position` returns
            // 0.0 when no HWM is saved — distinguish that from "user asked
            // to seek to absolute 0" by treating 0.0 as "not saved".
            let hwm = app_state.get_position(current.imdb_id.clone(), Some(current.title.clone()));
            if hwm <= 0.0 {
                return Json(json!({
                    "error": "No saved resume position for current stream. Pass an absolute position: `spela seek <secs>`."
                }));
            }
            hwm
        }
    };

    let stream_target =
        match compute_cast_seek_target(absolute_pos, current.ss_offset, current.duration) {
            Ok(t) => t,
            Err(e) => {
                return Json(json!({
                    "error": e.message(),
                    "absolute_target_secs": absolute_pos,
                    "ss_offset": current.ss_offset,
                    "duration": current.duration,
                }))
            }
        };

    let device = get_current_device(&state);
    let device_for_log = device.clone();
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.seek(&device, stream_target)
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            // Update the scrubber's live position IMMEDIATELY (don't wait for
            // the monitor's next ≤5s poll) so the web remote's next /api/position
            // reflects the seek target instead of the stale pre-seek reading.
            let (seek_res, seek_codec) = carry_quality_label(&state, &current.title);
            *lock_recover(&state.live_position) = Some(LivePosition {
                title: current.title.clone(),
                abs_secs: absolute_pos,
                dur: 0.0,
                // A just-issued seek is by definition not a stall.
                stalled: false,
                gone: false,
                video_resolution: seek_res.clone(),
                video_codec: seek_codec.clone(),
            });
            tracing::info!(
                "Seek: '{}' on '{}' to absolute {:.0}s (stream {:.0}s, ss_offset={:.0}s)",
                current.title,
                device_for_log,
                absolute_pos,
                stream_target,
                current.ss_offset
            );
            Json(json!({
                "status": "seeked",
                "device": device_for_log,
                "absolute_target_secs": absolute_pos,
                "stream_target_secs": stream_target,
                "ss_offset": current.ss_offset,
            }))
        }
        Ok(Err(e)) => Json(json!({"error": format!("cast.seek failed: {}", e)})),
        Err(e) => Json(json!({"error": format!("spawn_blocking failed: {}", e)})),
    }
}

async fn handle_volume(
    State(state): State<SharedState>,
    Json(req): Json<VolumeRequest>,
) -> Json<Value> {
    let level = match req.level {
        Some(l) => l,
        None => return Json(json!({"error": "Missing level (0-100) parameter"})),
    };
    let device = get_current_device(&state);
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.set_volume(&device, level)
    })
    .await;
    cast_result_to_json(result)
}

async fn handle_next(State(state): State<SharedState>) -> Json<Value> {
    navigate_episode(&state, 1).await
}

async fn handle_prev(State(state): State<SharedState>) -> Json<Value> {
    navigate_episode(&state, -1).await
}

async fn navigate_episode(state: &SharedState, direction: i32) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    let current = match &app_state.current {
        Some(c) if c.show.is_some() && c.season.is_some() && c.episode.is_some() => c,
        _ => return Json(json!({"error": "No show/episode context -- play a TV episode first"})),
    };

    let show = current.show.clone().unwrap();
    let cur_ep = current.episode.unwrap();
    let mut season = current.season.unwrap();
    let episode = if direction > 0 {
        cur_ep + 1
    } else if cur_ep > 1 {
        cur_ep - 1
    } else if season > 1 {
        season -= 1;
        99 // Will be clamped by results
    } else {
        return Json(json!({"error": "Already at first episode"}));
    };

    let mut result = match state
        .search_engine
        .search(
            &show,
            crate::search::MediaKind::Tv,
            Some(season),
            Some(episode),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return Json(json!({"error": e.to_string()})),
    };
    crate::search::truncate_ranked(&mut result.results);

    if !result.torrent_available || result.results.is_empty() {
        return Json(json!({
            "error": format!("No torrent found for S{:02}E{:02}", season, episode),
            "searched": result
        }));
    }

    let best = &result.results[0];
    // This path plays a magnet directly, so the result-id gate in `play_request`
    // never sees it. Same answer, same words.
    if let Some(why) = why_marked(best) {
        return Json(json!({"error": why, "no_release_yet": true}));
    }
    let target_parts: Vec<&str> = current.target.splitn(2, ':').collect();

    let play_req = PlayRequest {
        magnet: Some(best.magnet.clone()),
        result_id: None,
        target: target_parts.first().map(|s| s.to_string()),
        cast_name: target_parts.get(1).map(|s| s.to_string()),
        title: Some(format!("{} S{:02}E{:02}", show, season, episode)),
        file_index: best.file_index,
        no_subs: None,
        no_intro: None,
        smooth: Some(current.smooth),
        subtitle_lang: None,
        imdb_id: result.show.as_ref().and_then(|s| s.imdb_id.clone()),
        show: Some(show),
        season: Some(season),
        episode: Some(episode),
        seek_to: None,
        duration: None,
        quality: Some(best.quality.clone()),
        size: Some(best.size.clone()),
        poster_url: result.show.as_ref().and_then(|s| s.poster_url.clone()),
        allow_marked: None,
        burn_subs: None,
    };

    handle_play(State(state.clone()), Json(play_req)).await
}

// --- Helpers ---

pub(crate) fn parse_size_to_bytes(size_str: &str) -> Option<u64> {
    let lower = size_str.to_lowercase();
    let parts: Vec<&str> = lower.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let val: f64 = parts[0].parse().ok()?;
    let unit = parts[1];
    // Apr 30, 2026 (L2): unknown units (e.g. "PB", garbage) used to fall
    // through to a 1-byte multiplier, so "1.5 PB" parsed as 1.5 bytes —
    // silently broken Local Bypass size matching for any unit we don't
    // recognize. Return None on unknown unit so the caller treats the
    // input as invalid rather than wildly-wrong.
    let factor: u64 = match unit {
        "tb" | "tib" => 1024_u64.pow(4),
        "gb" | "gib" => 1024_u64.pow(3),
        "mb" | "mib" => 1024_u64.pow(2),
        "kb" | "kib" => 1024,
        "b" | "bytes" => 1,
        _ => return None,
    };
    Some((val * factor as f64) as u64)
}

/// Apr 30, 2026 (M7): validate IMDb ID format before saving to
/// resume_positions. Real IMDb IDs are `tt` followed by 7-9 digits;
/// our per-episode TV key extension appends `_sNNeMM`. Reject anything
/// that doesn't look like one of those — defends against state.json
/// growth via attacker-flood of bogus keys.
pub(crate) fn is_valid_imdb_id(s: &str) -> bool {
    let after_tt = match s.strip_prefix("tt") {
        Some(rest) => rest,
        None => return false,
    };
    // Numeric prefix (the IMDb digits) — at least 1, at most 12 digits.
    let mut digits = 0usize;
    let mut chars = after_tt.chars().peekable();
    while let Some(&c) = chars.peek() {
        if !c.is_ascii_digit() {
            break;
        }
        digits += 1;
        chars.next();
    }
    if digits == 0 || digits > 12 {
        return false;
    }
    // Optional per-episode suffix `_sNNeMM` (1-3 digit season, 1-4 digit episode).
    if let Some(c) = chars.next() {
        if c != '_' {
            return false;
        }
        if chars.next() != Some('s') {
            return false;
        }
        let mut season_digits = 0;
        while let Some(&c) = chars.peek() {
            if !c.is_ascii_digit() {
                break;
            }
            season_digits += 1;
            chars.next();
        }
        if season_digits == 0 || season_digits > 3 {
            return false;
        }
        if chars.next() != Some('e') {
            return false;
        }
        let mut episode_digits = 0;
        while let Some(&c) = chars.peek() {
            if !c.is_ascii_digit() {
                break;
            }
            episode_digits += 1;
            chars.next();
        }
        if episode_digits == 0 || episode_digits > 4 {
            return false;
        }
        if chars.next().is_some() {
            return false;
        }
    }
    true
}

/// Apr 30, 2026 (L7): validate poster_url before sending to Chromecast.
/// `req.poster_url` flows into cast metadata which the Chromecast then
/// fetches directly. An attacker controlling the field could point it
/// at any URL — including internal-network endpoints — to learn IP
/// reachability via the TV's request behavior. Constrain to TMDB image
/// CDN (the legitimate source — search.rs always uses this prefix).
pub(crate) fn is_valid_poster_url(url: &str) -> bool {
    url.starts_with("https://image.tmdb.org/") || url.starts_with("https://www.themoviedb.org/")
}

/// Apr 30, 2026: pure helper extracted from do_play's ~100-line Local
/// Bypass scan. Walks `media_dir` looking for a healthy on-disk match for
/// the requested play. Returns the path to a matching media file
/// (`.mp4` or `.mkv`, excluding `transcoded*` artifacts), or None if no
/// candidate passes the title/year/quality filters and health checks.
///
/// Decision matrix (Apr 8/15/18/19/25/28/29 incident-cluster):
///   1. Title-token match — folder/file name must match enough words from
///      the request title (via `title_tokens_match`).
///   2. Year filter — if request title contains "2025" or "2026", entry
///      must contain the same year. No-year requests skip this filter.
///   3. Quality filter — 2160p/4K requests only match 2160-named entries;
///      1080p requests only match 1080-named entries; other qualities are
///      generic.
///   4. Directory entries are descended; first internal `.mkv`/`.mp4`
///      passing `local_bypass_file_is_healthy` (with `.spela_done` marker
///      check) wins.
///   5. Top-level file entries pass `top_level_file_is_healthy`
///      (≥100 MB + non-sparse), no expected-size match — the FLUX
///      regression case.
///
/// Pure (filesystem-only) — testable via tempfile fixtures.
/// Parse a filename's SxxExx and test it against a required (season, episode).
/// Uses the shared `parse_episode_markers` so `S01E06` / `s01e06` / `1x06` all
/// normalize the same way. False if the name carries no episode marker.
fn name_matches_episode(name: &str, required: (u32, u32)) -> bool {
    let (_, s, e) = crate::search::parse_episode_markers(name);
    matches!((s, e), (Some(s2), Some(e2)) if s2 == required.0 && e2 == required.1)
}

/// Build the title used for Local Bypass matching / CurrentStream. When the
/// structured episode (`searching`) is set, use it. When it's absent — a
/// free-text episode query (e.g. a /home "Coming soon" tap searches
/// "Show S01E06" as text, so `searching` is None though the results ARE that
/// episode) — recover SxxExx from the RESULT title so the bypass stays
/// episode-strict instead of matching any on-disk episode of the show
/// (2026-08-23). Movies / no-episode results fall back to the show title, or
/// the raw result title when there's no show context.
/// Decide which title the Local-Bypass matcher should work from, given what the
/// caller sent and what the search context knows.
///
/// The distinction that matters: a caller's `title` is a DISPLAY label, while the
/// matcher needs an episode-bearing IDENTITY. The web remote sends `show.title`
/// ("Star City") with the episode stripped, so gating the derivation on "the
/// caller sent nothing" — as this did until 2026-08-31 — meant the derivation
/// effectively never ran for the app's main play path, and
/// `find_local_bypass_match`'s episode-strictness had no SxxExx to enforce.
/// Result: asking for S01E02 played the S01E01 file already on disk.
///
/// Returns `Some(identity)` when the caller's title should be upgraded, `None` to
/// leave it alone. A caller who already named an episode is always trusted.
pub(crate) fn choose_bypass_title(
    caller_title: Option<&str>,
    show_title: Option<&str>,
    searching: Option<(u32, u32)>,
    result_title: &str,
) -> Option<String> {
    let caller_names_episode = caller_title
        .map(|t| {
            let (_, s, e) = crate::search::parse_episode_markers(t);
            s.is_some() && e.is_some()
        })
        .unwrap_or(false);
    if caller_names_episode {
        return None;
    }
    Some(bypass_match_title(show_title, searching, result_title))
}

pub(crate) fn bypass_match_title(
    show_title: Option<&str>,
    searching: Option<(u32, u32)>,
    result_title: &str,
) -> String {
    match (show_title, searching) {
        (Some(t), Some((s, e))) => format!("{t} S{s:02}E{e:02}"),
        (Some(t), None) => {
            let (_, s, e) = crate::search::parse_episode_markers(result_title);
            match (s, e) {
                (Some(s), Some(e)) => format!("{t} S{s:02}E{e:02}"),
                _ => t.to_string(),
            }
        }
        (None, _) => result_title.to_string(),
    }
}

/// Pick between several on-disk files that all legitimately match one title.
///
/// 2026-09-11 (Contact): `find_local_bypass_match` returned the FIRST healthy
/// hit, so with two copies of one film on disk — a 3.68 GB HEVC and a 41.28 GB
/// remux — which one played was decided by `read_dir` order. A request carrying
/// the 3.68 GB result's size was served the 41.28 GB remux (36.8 Mbps), which
/// no mobile hotspot can carry; VLC reconnected and walked backwards for
/// minutes. The ±25% size window that would have caught it was removed
/// 2026-06-30 for a good reason (a high-bitrate x264 and an efficient x265 copy
/// of the same title differ 2×+, and the window wrongly rejected complete
/// copies). That removal stays: a LONE candidate still matches at any size.
/// What is restored is only the tie-break — among SEVERAL, take the one closest
/// to what the caller asked for.
fn better_bypass_candidate(
    best: &mut Option<(u64, std::path::PathBuf)>,
    cand: std::path::PathBuf,
    expected_bytes: u64,
) {
    // expected_bytes == 0 means the caller has no size to aim at (a library tap
    // or a title-only play). Nothing to rank by, so keep first-match-wins.
    if expected_bytes == 0 {
        if best.is_none() {
            *best = Some((0, cand));
        }
        return;
    }
    let Ok(md) = std::fs::metadata(&cand) else {
        return;
    };
    let dist = md.len().abs_diff(expected_bytes);
    if best.as_ref().is_none_or(|(d, _)| dist < *d) {
        *best = Some((dist, cand));
    }
}

/// Season packs may have a release/season/episode layout. Walk only within a
/// title-matched release, at bounded depth, and never follow symlinked entries.
/// Selection, quality, size and physical-completeness checks remain at the caller.
fn nested_release_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() {
            files.push(entry.path());
        } else if kind.is_dir() && depth > 0 {
            files.extend(nested_release_files(&entry.path(), depth - 1));
        }
    }
    files
}

pub(crate) fn find_local_bypass_match(
    media_dir: &std::path::Path,
    title: &str,
    quality: Option<&str>,
    expected_bytes: u64,
    corrupt_files: &std::collections::HashSet<String>,
) -> Option<std::path::PathBuf> {
    // Episode-strictness (2026-08-23): if the request names a specific episode,
    // the on-disk match MUST be that episode — a top-level file's own SxxExx, or
    // a season-pack dir's INNER file's SxxExx — never a sibling episode of the
    // same show. Closes two bugs: (1) a bare show title (searching=None, e.g. a
    // /home Coming-soon tap that reached the caller before `bypass_match_title`)
    // matching any episode folder; (2) a season-pack dir ("Show.S01.WEBRip...")
    // being invisible because its NAME lacks "S01E06", so packed episodes were
    // needlessly re-downloaded. Movies (no SxxExx in the title) keep pure
    // title+year+quality matching, unchanged.
    let (show_only, req_season, req_episode) = crate::search::parse_episode_markers(title);
    let required_se = match (req_season, req_episode) {
        (Some(s), Some(e)) => Some((s, e)),
        _ => None,
    };
    // For the show/dir-name token match, use the episode-STRIPPED title when an
    // episode is required, so a season-pack dir still matches (the episode is
    // verified on the inner file, not the dir name). The year survives in
    // show_only (only the SxxExx is stripped), so the year filter is unaffected.
    let name_match_title: &str = if required_se.is_some() {
        &show_only
    } else {
        title
    };

    // Collect every legitimate match, then tie-break by closeness to
    // `expected_bytes` (see `better_bypass_candidate`). Scanning the whole
    // directory instead of short-circuiting costs one stat per candidate.
    let mut best: Option<(u64, std::path::PathBuf)> = None;
    for (folder_name, path, is_dir) in crate::library_origin::root_entries(media_dir) {
        // The library view asks by the entry's exact name, which the token
        // match misses for an episode (its marker is stripped from the request).
        let exact = folder_name.eq_ignore_ascii_case(title);
        if !exact && !title_tokens_match(&folder_name, name_match_title) {
            continue;
        }
        let matches_year = if title.contains("2026") {
            folder_name.contains("2026")
        } else if title.contains("2025") {
            folder_name.contains("2025")
        } else {
            true
        };
        if !matches_year {
            continue;
        }
        let matches_quality = match quality {
            Some(q) => {
                let q_lower = q.to_lowercase();
                if q_lower.contains("2160p") || q_lower.contains("4k") {
                    folder_name.contains("2160p")
                        || folder_name.contains("4k")
                        || folder_name.contains("2160")
                } else if q_lower.contains("1080p") {
                    folder_name.contains("1080p") || folder_name.contains("1080")
                } else {
                    true
                }
            }
            None => true,
        };
        if !matches_quality {
            continue;
        }

        let has_done_marker = path.join(".spela_done").exists();
        // If the DIR name itself already names the requested episode, it's a
        // single-episode folder whose inner file may be generically named
        // ("a.mkv", "video.mkv") — accept any healthy video inside. Only when
        // the dir name does NOT name the episode (a season pack, "Show.S01...")
        // do we require the INNER file to carry the exact SxxExx.
        let dir_name_has_episode =
            required_se.is_some_and(|se| name_matches_episode(&folder_name, se));

        if is_dir {
            {
                for sub_path in nested_release_files(&path, 3) {
                    let fname = sub_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let ext = sub_path.extension().and_then(|s| s.to_str()).unwrap_or("");
                    if (ext == "mp4" || ext == "mkv") && !fname.starts_with("transcoded") {
                        // Episode gate: satisfied if the dir name already names
                        // the episode (single-episode folder) OR the inner file
                        // does (season pack). Skips a sibling episode's file.
                        if let Some(se) = required_se {
                            if !dir_name_has_episode && !name_matches_episode(fname, se) {
                                continue;
                            }
                        }
                        if local_bypass_file_is_healthy(&sub_path, has_done_marker, expected_bytes)
                        {
                            // Apr 30, 2026: skip paths flagged corrupt by a
                            // prior transcode's ffmpeg.log inspection.
                            if corrupt_files.contains(&sub_path.to_string_lossy().to_string()) {
                                tracing::warn!(
                                    "Local Bypass: skipping known-corrupt source {:?}",
                                    sub_path
                                );
                                continue;
                            }
                            better_bypass_candidate(&mut best, sub_path, expected_bytes);
                        }
                    }
                }
            }
        } else {
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            // Episode gate for a top-level file: with the episode-stripped
            // show-name match above, re-assert the exact episode here (was
            // previously enforced incidentally via the full-title substring).
            let episode_ok = required_se.is_none_or(|se| name_matches_episode(fname, se));
            if episode_ok
                && (ext == "mp4" || ext == "mkv")
                && !fname.starts_with("transcoded")
                && top_level_file_is_healthy(&path, expected_bytes)
            {
                if corrupt_files.contains(&path.to_string_lossy().to_string()) {
                    tracing::warn!(
                        "Local Bypass: skipping known-corrupt top-level source {:?}",
                        path
                    );
                    continue;
                }
                better_bypass_candidate(&mut best, path, expected_bytes);
            }
        }
    }
    best.map(|(_, p)| p)
}

/// v3.6.0 Local Library Streaming: scan `roots` in order, returning the
/// first healthy `find_local_bypass_match` hit. The caller is responsible
/// for ordering (pass `media_dir` first so a cached/just-downloaded copy
/// wins over a colder library copy — no reason to prefer a slower path).
///
/// Pure (filesystem-only) — testable via tempfile fixtures. Empty `roots`
/// or all-missing roots => `None` (caller falls through to remote origins
/// then torrent). See `docs/LOCAL_LIBRARY_STREAMING_PLAN.md`.
pub(crate) fn first_local_bypass_match(
    roots: &[std::path::PathBuf],
    title: &str,
    quality: Option<&str>,
    expected_bytes: u64,
    corrupt_files: &std::collections::HashSet<String>,
) -> Option<std::path::PathBuf> {
    for root in roots {
        if let Some(p) =
            find_local_bypass_match(root, title, quality, expected_bytes, corrupt_files)
        {
            tracing::info!(
                "Local Bypass: matched in {:?}: {:?} (expected {}B)",
                root,
                p,
                expected_bytes
            );
            return Some(p);
        }
    }
    None
}

/// v3.6.0: build the origin stream URL from a (trailing-slash-trimmed)
/// origin base + an opaque handle minted by that origin's
/// `/library/match`. Pure — pins the format + double-slash safety.
pub(crate) fn build_remote_stream_url(origin_base: &str, handle: &str) -> String {
    format!(
        "{}/library/stream?h={}",
        origin_base.trim_end_matches('/'),
        handle
    )
}

/// Resolve a library title to a VLC-openable RAW stream URL (no transcode) — the
/// library counterpart of `resolve_result_for_vlc`. Mirrors do_play's remote-origin
/// Local Bypass (liveness ping → `/library/match` → `build_remote_stream_url`) so a
/// library title opened in VLC streams the EXACT serve-library file the Chromecast
/// path would, just decoded natively by VLC (no server NVENC). Remote origins only
/// for now — Fredrik's library lives on a remote serve-library origin; a server-local
/// curated dir would need a local raw-serve endpoint (TODO if one is ever added).
async fn resolve_library_vlc_url(
    state: &SharedState,
    title: &str,
    file: Option<&str>,
) -> Option<String> {
    const PING_TIMEOUT_SECS: u64 = 2;
    const MATCH_TIMEOUT_SECS: u64 = 25;
    for origin in &state.config.remote_origins {
        let base = origin.trim_end_matches('/');
        let client = reqwest::Client::new();
        let alive = matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(PING_TIMEOUT_SECS),
                client
                    .get(format!("{}/library/stream", base))
                    .query(&[("h", "__spela_liveness__")])
                    .send(),
            )
            .await,
            Ok(Ok(_))
        );
        if !alive {
            continue;
        }
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(MATCH_TIMEOUT_SECS),
            client
                .get(format!("{}/library/match", base))
                .query(&[("title", title), ("file", file.unwrap_or(""))])
                .send(),
        )
        .await;
        if let Ok(Ok(r)) = resp {
            if r.status().is_success() {
                if let Ok(v) = r.json::<serde_json::Value>().await {
                    if let Some(handle) = v.get("handle").and_then(|h| h.as_str()) {
                        return Some(build_remote_stream_url(base, handle));
                    }
                }
            }
        }
    }
    None
}

fn local_bypass_file_is_healthy(
    path: &std::path::Path,
    has_done_marker: bool,
    expected_bytes: u64,
) -> bool {
    // Apr 30, 2026 (M8 TOCTOU defense): refuse symlinks. A symlink in
    // ~/media/ that points to a sensitive file (e.g. /etc/shadow on a
    // shared host, or a co-tenant's data on an NFS-mounted media_dir)
    // would otherwise let ffmpeg probe + transcode it into the HLS
    // stream the Chromecast renders.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            tracing::warn!("local_bypass: refusing symlinked path {:?}", path);
            return false;
        }
        Ok(_) => {}
        Err(_) => return false,
    }
    // Three-tier health model:
    //   1. expected_bytes > 0  → strict ±1% size match (torrent path;
    //      disambiguates files inside a season pack).
    //   2. .spela_done marker  → completed ~/media download, no size
    //      context needed — just confirm non-sparse.
    //   3. NEITHER (v3.6.0 Local Library Streaming) → a curated external
    //      library dir entry matched by `serve-library` / a remote-origin
    //      play. There is no torrent size and no marker, but title + year
    //      + quality were ALREADY matched by the caller. Trust them and
    //      apply the SAME lenient bar as top-level single-file releases
    //      (≥100 MB, non-sparse) — exactly the `top_level_file_is_healthy`
    //      reasoning. Without tier 3 every directory-style library film
    //      (the majority of a real archive: `Inception (2010)/`,
    //      `Possession.1981.../`, …) is invisible to Bypass — the
    //      serve-library dead-on-arrival bug caught during the v3.6.0
    //      deploy. Tiers 1 & 2 are unchanged, so the torrent and
    //      completed-download paths behave byte-identically.
    if expected_bytes > 0 {
        return is_physically_full(path, expected_bytes);
    }
    if has_done_marker {
        return is_physically_full(path, 0);
    }
    top_level_file_is_healthy(path, 0)
}

// Allocation is a conservative prerequisite, not a checksum. Do not relax it
// for compression: compressed files need independent completion evidence.
fn allocation_covers_file(physical_bytes: u64, logical_bytes: u64) -> bool {
    logical_bytes > 0 && physical_bytes >= logical_bytes
}

fn is_physically_full(path: &std::path::Path, expected_bytes: u64) -> bool {
    if let Ok(meta) = std::fs::metadata(path) {
        let logical_size = meta.len();
        // Logical size must be at least 99% of expected size
        if expected_bytes > 0 && logical_size < (expected_bytes as f64 * 0.99) as u64 {
            return false;
        }
        // Physical blocks check (Unix only): blocks() are 512-byte units.
        // Sparse files have blocks() * 512 < logical_size.
        // Missing allocation is not filesystem overhead. A percentage allowance
        // lets near-complete torrents bypass piece-aware streaming and serve zeros.
        let physical_size = crate::platform::allocated_bytes(path, &meta);
        if !allocation_covers_file(physical_size, logical_size) {
            tracing::debug!(
                "Local Bypass: File is sparse (physical {} < logical {}). Rejecting.",
                physical_size,
                logical_size
            );
            return false;
        }
        true
    } else {
        false
    }
}

/// Top-level file health check (Apr 15, 2026): trust the filename for content
/// identity and only sanity-check that the file is large enough to be a movie
/// and is not sparse.
///
/// Why this exists: `is_physically_full` enforces a strict ±1% logical-size
/// match against the search result's expected size, but for top-level
/// single-file releases the user often already has SOME release of the same
/// content on disk (different group, different remux, different audio mix)
/// whose logical size differs by a few hundred MB. The directory-bypass path
/// is correct to be strict because it has to disambiguate multiple files in a
/// season pack; the top-level path doesn't — `matches_title` + `matches_year`
/// + `matches_quality` already prove it's the right show / season / episode /
/// resolution. Forcing a fresh torrent download on every play "because the
/// FLUX remux is 311 MB smaller than the DUAL.5.1 remux" is the bug that
/// made The.Boys.S05E01...FLUX.mkv invisible to Bypass on Apr 15, 2026.
///
/// Sanity floor: 100 MB. Anything smaller than that is a partial download or
/// a stub file, not a real movie file.
///
/// 2026-06-30: the expected-size WINDOW (formerly ±25% of the ranked torrent's
/// size) was REMOVED here. It contradicted this function's own intent: a complete
/// different-release copy of the same episode legitimately varies 2x or more in
/// size (a high-bitrate x264 vs an efficient x265 of the same 1080p episode),
/// and the window wrongly rejected it, forcing a fresh torrent download. The
/// Pantheon glhf(3.4GB)-vs-CATS(1.71GB) rejection was this bug. Content identity
/// is already proven upstream (title + year + quality); the NON-SPARSE check
/// below is the real completeness guard.
///
/// 2026-09-05 — that removal's PREMISE has since been falsified, and the
/// correction lives one layer up rather than here. "Size-vs-ranked-torrent
/// carried no reliable signal" was true while the ranker sorted on seeds and
/// resolution; it stopped being true when `size_tier` made size the quality
/// signal it ranks on. `resolve_local_file_impl` now applies a ONE-SIDED floor
/// (`bypass_size_is_acceptable`, `MIN_BYPASS_SIZE_FRACTION`): bigger is always
/// fine, and only a material downgrade is refused. That keeps everything the
/// June removal was protecting — a remux a few hundred MB smaller still bypasses
/// — while stopping a 1.00 GB rip from standing in for a 5.09 GB release, which
/// it did on 2026-09-05 and thereby made the whole bitrate tier invisible. This
/// function is left lenient so the fix has ONE home. The directory-bypass path
/// keeps its strict ±1% check (`is_physically_full`) because it must
/// disambiguate multiple files inside a season pack.
fn top_level_file_is_healthy(path: &std::path::Path, _expected_bytes: u64) -> bool {
    const MIN_MOVIE_SIZE_BYTES: u64 = 100 * 1024 * 1024;
    if let Ok(meta) = std::fs::metadata(path) {
        let logical_size = meta.len();
        if logical_size < MIN_MOVIE_SIZE_BYTES {
            return false;
        }
        let physical_size = crate::platform::allocated_bytes(path, &meta);
        if !allocation_covers_file(physical_size, logical_size) {
            tracing::debug!(
                "Local Bypass: Top-level file is sparse (physical {} < logical {}). Rejecting.",
                physical_size,
                logical_size
            );
            return false;
        }
        true
    } else {
        false
    }
}

/// 2026-06-30: physical (on-disk, Unix `blocks()*512`) and logical (`len()`)
/// byte totals for a media path. For a FILE, that file. For a DIR, the sum
/// across its `.mkv`/`.mp4` media files (skipping `transcoded*`). Used to
/// gauge how much of a (possibly sparse) download is actually present.
fn phys_logical_bytes(path: &std::path::Path) -> (u64, u64) {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return (0, 0),
    };
    if meta.is_file() {
        return (crate::platform::allocated_bytes(path, &meta), meta.len());
    }
    if meta.is_dir() {
        let (mut phys, mut logi) = (0u64, 0u64);
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten() {
                let p = e.path();
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if (ext == "mkv" || ext == "mp4") && !fname.starts_with("transcoded") {
                    if let Ok(m) = std::fs::metadata(&p) {
                        phys += crate::platform::allocated_bytes(&p, &m);
                        logi += m.len();
                    }
                }
            }
        }
        return (phys, logi);
    }
    (0, 0)
}

/// Normalize a release name to lowercase ASCII alphanumerics (dropping a
/// trailing file extension), so two names for the SAME exact release compare
/// equal regardless of dots / brackets / spacing. Distinct releases keep
/// distinct normals (their group tag + codec differ), so containment matching
/// on these won't cross-match CATS vs glhf.
/// `resolution_tier`'s "no resolution named" value. Named because two separate
/// guards below key off it and a bare `4` reads as a resolution rather than the
/// absence of one.
const RES_UNKNOWN: u32 = 4;

fn normalize_release_name(s: &str) -> String {
    let stem = match s.rsplit_once('.') {
        Some((stem, ext))
            if !ext.is_empty()
                && ext.len() <= 4
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            stem
        }
        _ => s,
    };
    stem.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 2026-06-30: on-disk partial-download percentage (0-100) for THIS exact
/// release, or `None` if no prior download of it is present. Matches the
/// result's release name against `media_dir` entries (file OR folder) by
/// normalized-name containment, then measures physically-present vs logical
/// bytes (a librqbit partial pre-allocates the logical size and fills it
/// sparsely as pieces arrive). Tapping a `Some(<100)` source replays the same
/// magnet → librqbit `overwrite: true` resumes the remaining fraction instead
/// of re-downloading it. Pure (filesystem-only) — testable via tempfiles.
fn result_partial_pct(
    media_dir: &std::path::Path,
    result: &crate::search::TorrentResult,
) -> Option<u8> {
    let want = normalize_release_name(&result.title);
    if want.len() < 8 {
        return None; // too short to match a release reliably
    }
    // Name containment alone is too loose: `normalize_release_name` reduces every
    // "Predestination 2014 1080p ..." to a common prefix, and a short on-disk name
    // (e.g. the folder "Predestination (2014) [1080p]" → "predestination20141080p")
    // is a SUBSTRING of every 1080p result → all 10 releases falsely showed "on
    // disk" (2026-08-08). SIZE is the release discriminator: an 18GB remux ≠ the
    // 1.44GB YIFY file. Require the on-disk logical size to match the result's size
    // (±12% absorbs GiB-vs-GB reporting). No parseable size → no on-disk claim
    // (a false-negative badge beats ten false-positive ones).
    let want_bytes = parse_size_to_bytes(&result.size)?;
    // Candidate FILES: top-level entries + one level inside directories. A library
    // folder ("Predestination (2014) [1080p]") holds the real release file INSIDE
    // it, so its generic folder name must NOT be the match key — match the inner
    // file's name + size instead (2026-08-08: the folder name was a substring of
    // every 1080p result → all flagged on disk).
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for entry in std::fs::read_dir(media_dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                candidates.extend(rd.flatten().map(|e| e.path()));
            }
        } else {
            candidates.push(p);
        }
    }
    // The RESULT's resolution, taken from the parsed `quality` field first and the
    // title only as a fallback. 2026-09-14: this is load-bearing precisely because a
    // release title can carry no resolution token at all (see the collision below),
    // while Torrentio's `quality` still knows it is a 4K.
    let want_res = {
        let t = crate::search::resolution_tier(&result.quality);
        if t != RES_UNKNOWN {
            t
        } else {
            crate::search::resolution_tier(&result.title)
        }
    };

    // Collect every candidate that survives the guards, then pick the BEST — the
    // old code returned the first, and `read_dir` order is arbitrary, so with two
    // plausible files on disk the badge was a coin flip.
    let mut matches: Vec<(bool, f64, u8)> = Vec::new(); // (exact name, |1-ratio|, pct)
    for path in candidates {
        let Some(fname) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if fname.starts_with("transcoded") {
            continue;
        }
        let got = normalize_release_name(&fname);
        // Forward containment: the on-disk file name must contain the FULL result
        // release name (an exact download, possibly with a tracker suffix). NOT the
        // reverse — a short generic name being a substring of every result is the bug.
        if got.len() < 8 || !got.contains(&want) {
            continue;
        }
        // 2026-09-14: containment + a size window is NOT identity when the result
        // title is GENERIC. `Terminator 3 Rise of the Machines 2003.mkv` (a real
        // Torrentio title for a 21.89 GB 4K HDR release, carrying no resolution,
        // codec or group token) normalizes to a strict PREFIX of the fully-
        // downloaded 1080p `...TrueHD.5.1.AVC.REMUX-FraMeSToR` sitting beside it,
        // and 22.20 GB against 21.89 GB is 1.4% — far inside the ±12% window. So
        // the badge read "✓ on disk" for a 4K that had 13% of its bytes, and the
        // play that followed downloaded 21.89 GB the badge said were already there.
        //
        // No size window can separate those two; they genuinely are the same size.
        // RESOLUTION can: a file whose name says 1080p is not a 2160p release. Only
        // applied when BOTH sides name a resolution, so a bare-vs-bare pair falls
        // back to name + size exactly as before.
        let got_res = crate::search::resolution_tier(&fname);
        if want_res != RES_UNKNOWN && got_res != RES_UNKNOWN && want_res != got_res {
            continue;
        }
        let (phys, logi) = phys_logical_bytes(&path);
        if logi == 0 {
            continue; // empty/placeholder entry — keep scanning for the real file
        }
        let ratio = logi as f64 / want_bytes as f64;
        if !(0.88..=1.12).contains(&ratio) {
            continue; // a different-sized release of the same title — not this one
        }
        let pct = ((phys as f64 / logi as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        matches.push((got == want, (1.0 - ratio).abs(), pct));
    }
    // An exact normalized-name equality beats a mere prefix; among equals, the
    // closest size. Without this the partially-downloaded 4K lost to a complete
    // 1080p that merely contained its name.
    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let pct = matches.first()?.2;
    (pct >= 1).then_some(pct)
}

async fn handle_targets(State(state): State<SharedState>) -> Json<Value> {
    let tv = (!state.config.dlna_tv.is_empty()).then(|| {
        Some(state.config.dlna_tv_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "TV".into())
    });
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.discover()
    })
    .await;
    match result {
        Ok(Ok(devices)) => {
            Json(json!({"targets": devices, "renderer": renderer_target(&state.config), "tv": tv}))
        }
        Ok(Err(e)) => Json(
            json!({"error": e.to_string(), "targets": [], "renderer": renderer_target(&state.config), "tv": tv}),
        ),
        Err(e) => Json(
            json!({"error": e.to_string(), "targets": [], "renderer": renderer_target(&state.config), "tv": tv}),
        ),
    }
}

/// `POST /tv/play`: put a library film (`title`, optional `file`) or one of
/// spela's own stream addresses (`url`) on the DLNA TV.
async fn handle_tv_play(State(state): State<SharedState>, Json(body): Json<Value>) -> Json<Value> {
    // Spawned: making a copy can outlast the phone's wait, and must finish.
    let played = tokio::spawn(async move { tv_play(&state, &body).await }).await;
    match played.unwrap_or_else(|e| Err(e.into())) {
        Ok((title, from)) => Json(json!({"ok": true, "title": title, "resumed_from": from})),
        Err(e) => {
            tracing::warn!("TV play failed: {e:#}");
            Json(json!({"ok": false, "error": e.to_string()}))
        }
    }
}

/// Where to pick a film up again: a little before where it was left, or the
/// start when nothing worth keeping was seen.
fn tv_resume_from(saved: f64) -> f64 {
    if saved > 120.0 {
        saved - 10.0
    } else {
        0.0
    }
}

async fn tv_play(state: &SharedState, body: &Value) -> anyhow::Result<(String, f64)> {
    let text = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let tv = state.config.dlna_tv.clone();
    anyhow::ensure!(!tv.is_empty(), "no TV is configured (dlna_tv)");
    let base = format!("http://{}:{}", state.config.stream_host, state.config.port);
    let title = text("title").unwrap_or("spela").to_string();
    // The name the place is kept under: the file for a library episode.
    let kept_as = text("file").or_else(|| text("title")).map(str::to_string);
    let restart = body.get("restart").and_then(Value::as_bool) == Some(true);
    let saved = if restart {
        0.0
    } else {
        AppState::load(&state.state_dir).get_position(None, kept_as.clone())
    };
    let wanted_from = tv_resume_from(saved);

    if let Some(url) = text("url") {
        // Only spela's own streams: the TV is not to be sent anywhere else.
        anyhow::ensure!(
            url.starts_with(&format!("{base}/vlc/")),
            "not one of spela's stream addresses"
        );
        let subs = url.replacen("/stream?", "/sub.srt?", 1);
        let subs = (subs != url).then_some(subs);
        let wanted = url
            .split(['?', '&'])
            .find_map(|p| p.strip_prefix("al="))
            .unwrap_or("en,eng");
        let from = if wanted_from > 0.0 {
            crate::tv::keyframe_before(url, wanted_from).await?
        } else {
            0.0
        };
        if let Some(copy) = crate::tv::copy_for_tv(url, wanted, from, &state.state_dir).await? {
            let bytes = match &subs {
                Some(s) => fetch_subtitle(s).await,
                None => None,
            };
            let bytes = subtitle_from(state, bytes, from);
            let given = tv_give(state, &tv, &title, &base, copy, bytes).await?;
            follow_tv(state, given, kept_as, from);
            return Ok((title, from));
        }
        crate::tv::play(&tv, &title, url, subs.as_deref(), "video/x-matroska").await?;
        follow_tv(state, url.to_string(), kept_as, 0.0);
        return Ok((title, 0.0));
    }

    let wanted = text("file").or_else(|| text("title")).context_missing()?;
    let mut roots = vec![resolve_media_dir(state)];
    roots.extend(state.config.library_dirs());
    let corrupt = AppState::load(&state.state_dir).corrupt_files;
    let path = first_local_bypass_match(&roots, wanted, None, 0, &corrupt)
        .ok_or_else(|| anyhow::anyhow!("that film is not on this computer's library"))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let subs = tv_subtitle(state, &path, &name).await;
    let source = path.to_string_lossy().to_string();
    let from = if wanted_from > 0.0 {
        crate::tv::keyframe_before(&source, wanted_from).await?
    } else {
        0.0
    };
    let path = crate::tv::copy_for_tv(&source, "en,eng", from, &state.state_dir)
        .await?
        .unwrap_or(path);
    let subs = subtitle_from(state, subs, from);
    let given = tv_give(state, &tv, &title, &base, path, subs).await?;
    follow_tv(state, given, kept_as, from);
    Ok((title, from))
}

/// The subtitle moved `from` seconds earlier, to match a copy that starts there.
fn subtitle_from(state: &SharedState, subs: Option<Vec<u8>>, from: f64) -> Option<Vec<u8>> {
    if from <= 0.0 {
        return subs;
    }
    let whole = state.state_dir.join("tv-subs-whole.srt");
    let cut = state.state_dir.join("tv-subs-cut.srt");
    let raw = subs?;
    let text = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
    std::fs::write(&whole, text).ok()?;
    crate::transcode::shift_srt(&whole, &cut, from).ok()?;
    std::fs::read(cut).ok().map(|b| crate::tv::srt_for_tv(&b))
}

/// Keep the film's place while the TV plays it. The TV only answers when asked,
/// so ask until it has moved on to something else or gone quiet.
fn follow_tv(state: &SharedState, given: String, kept_as: Option<String>, from: f64) {
    let Some(kept_as) = kept_as else { return };
    let number = state
        .tv_play_number
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    let state = state.clone();
    tokio::spawn(async move {
        let mut elsewhere = 0;
        // Six quiet minutes end it; a pause keeps the same address and position.
        while elsewhere < 24 {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            if state
                .tv_play_number
                .load(std::sync::atomic::Ordering::SeqCst)
                != number
            {
                return;
            }
            match crate::tv::position(&state.config.dlna_tv).await {
                Ok((uri, at, length)) if uri.replace("&amp;", "&") == given => {
                    elsewhere = 0;
                    if at > 0.0 {
                        let mut kept = AppState::load(&state.state_dir);
                        kept.save_position_smart(
                            None,
                            Some(kept_as.clone()),
                            from + at,
                            length.map(|l| from + l),
                        );
                        if let Err(e) = kept.save(&state.state_dir) {
                            tracing::warn!("could not keep the TV's place: {e:#}");
                        }
                    }
                }
                _ => elsewhere += 1,
            }
        }
    });
}

async fn fetch_subtitle(url: &str) -> Option<Vec<u8>> {
    let response = reqwest::get(url).await.ok()?.error_for_status().ok()?;
    let bytes = response.bytes().await.ok()?;
    Some(crate::tv::srt_for_tv(&bytes))
}

/// Hand the TV one file on this computer, served at `/tv/film.<ext>`.
async fn tv_give(
    state: &SharedState,
    tv: &str,
    title: &str,
    base: &str,
    path: PathBuf,
    subs: Option<Vec<u8>>,
) -> anyhow::Result<String> {
    let sub_url = subs.is_some().then(|| format!("{base}/tv/subs.srt"));
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let mime = crate::tv::mime_for(&path.to_string_lossy());
    *lock_recover(&state.tv_file) = Some((path, subs));
    let video = format!("{base}/tv/film.{ext}");
    crate::tv::play(tv, title, &video, sub_url.as_deref(), mime).await?;
    Ok(video)
}

trait MissingTitle<T> {
    fn context_missing(self) -> anyhow::Result<T>;
}

impl<T> MissingTitle<T> for Option<T> {
    fn context_missing(self) -> anyhow::Result<T> {
        self.ok_or_else(|| anyhow::anyhow!("title required"))
    }
}

/// The subtitle beside the film, else one fetched for it.
async fn tv_subtitle(state: &SharedState, film: &std::path::Path, name: &str) -> Option<Vec<u8>> {
    let media_dir = resolve_media_dir(state);
    if let Some(found) = crate::subtitles::sidecar_subtitle(film, &media_dir) {
        return std::fs::read(found).ok().map(|b| crate::tv::srt_for_tv(&b));
    }
    let (title, year) = crate::library_origin::parse_library_name(name);
    let (show, season, episode) = crate::search::parse_episode_markers(name);
    let title = if season.is_some() {
        crate::search::clean_title_for_tmdb(&show)
    } else {
        title
    };
    let meta = state
        .search_engine
        .title_meta(&title, season.is_some(), false, None, None, year)
        .await;
    let imdb = meta.get("imdb_id").and_then(Value::as_str)?;
    crate::subtitles::fetch_subtitles(
        &reqwest::Client::new(),
        imdb,
        season,
        episode,
        "eng",
        &media_dir,
        Some(film),
    )
    .await
    .ok()
    .flatten()?;
    std::fs::read(media_dir.join("subtitle_eng.srt"))
        .ok()
        .map(|b| crate::tv::srt_for_tv(&b))
}

async fn with_dlna_headers(mut response: axum::response::Response) -> axum::response::Response {
    let out = response.headers_mut();
    out.insert(
        "transferMode.dlna.org",
        "Streaming".parse().expect("static"),
    );
    out.insert(
        "contentFeatures.dlna.org",
        crate::tv::DLNA_FEATURES.parse().expect("static"),
    );
    response
}

/// `POST /tv/control` `{"action": "pause"|"play"|"stop"}`.
async fn handle_tv_control(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match crate::tv::control(&state.config.dlna_tv, action).await {
        Ok(()) => Json(json!({"ok": true})),
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

/// `GET /tv/film.<ext>` and `/tv/subs.srt`: what the TV fetches.
async fn handle_tv_file(
    State(state): State<SharedState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let current = lock_recover(&state.tv_file).clone();
    let Some((path, subs)) = current else {
        return (axum::http::StatusCode::NOT_FOUND, "nothing to play").into_response();
    };
    if name == "subs.srt" {
        return match subs {
            Some(s) => (
                [(axum::http::header::CONTENT_TYPE, "text/srt; charset=utf-8")],
                s,
            )
                .into_response(),
            None => (axum::http::StatusCode::NOT_FOUND, "no subtitle").into_response(),
        };
    }
    let mime = crate::tv::mime_for(&name);
    let mut response = with_dlna_headers(serve_static_with_range(path, mime, &headers).await).await;
    let out = response.headers_mut();
    if subs.is_some() {
        let url = format!(
            "http://{}:{}/tv/subs.srt",
            state.config.stream_host, state.config.port
        );
        if let Ok(v) = url.parse() {
            out.insert("CaptionInfo.sec", v);
        }
    }
    response
}

async fn handle_streaming(State(state): State<SharedState>) -> Json<Value> {
    let items = lock_recover(&state.streaming).items.clone();
    Json(json!({"enabled": !state.config.appletv_helper.is_empty(), "items": items}))
}

/// The helper's report. Accepted from this computer only.
async fn handle_streaming_report(
    State(state): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(now): Json<crate::streaming::NowPlaying>,
) -> Json<Value> {
    if !state.config.appletv_helper.is_empty() && peer.ip().is_loopback() {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        lock_recover(&state.streaming).report(now, at, STREAMING_ADD_AFTER_SECS);
    }
    Json(json!({"ok": true}))
}

async fn handle_streaming_remove(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let title = body.get("title").and_then(Value::as_str).unwrap_or("");
    lock_recover(&state.streaming).remove(title);
    Json(json!({"ok": true}))
}

/// Open the programme's app on the Apple TV.
async fn handle_streaming_open(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let title = body.get("title").and_then(Value::as_str).unwrap_or("");
    let app = lock_recover(&state.streaming)
        .find(title)
        .map(|i| i.now.app.clone());
    let (Some(app), Some((program, args))) = (
        app.filter(|a| !a.is_empty()),
        state.config.appletv_helper.split_first(),
    ) else {
        return Json(json!({"ok": false, "error": "nothing to open"}));
    };
    let run = tokio::process::Command::new(program)
        .args(args)
        .args(["open", "--app", &app])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(40), run).await {
        Ok(Ok(out)) if out.status.success() => Json(json!({"ok": true})),
        Ok(Ok(out)) => Json(json!({"ok": false, "error":
            String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("helper failed")})),
        _ => Json(json!({"ok": false, "error": "the Apple TV helper did not run"})),
    }
}

/// Keep the Apple TV helper watching for as long as the server runs.
async fn watch_apple_tv(command: Vec<String>, port: u16) {
    let Some((program, args)) = command.split_first() else {
        return;
    };
    loop {
        let child = tokio::process::Command::new(program)
            .args(args)
            .args(["watch", "--server", &format!("http://127.0.0.1:{port}")])
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let status = match child {
            // The pipe stays open as long as spela runs; the helper exits when it closes.
            Ok(mut child) => {
                let _pipe = child.stdin.take();
                child.wait().await
            }
            Err(e) => Err(e),
        };
        match status {
            Ok(status) => tracing::warn!("Apple TV helper ended: {status}"),
            Err(e) => tracing::warn!("Apple TV helper did not start: {e}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}

const STREAMING_ADD_AFTER_SECS: u64 = 300;

/// The renderer target the web remote may offer, or null when none is configured.
fn renderer_target(config: &Config) -> Value {
    match config
        .renderer_watch_url
        .as_deref()
        .filter(|u| !u.is_empty())
    {
        Some(_) => json!({"name": config.renderer_name}),
        None => Value::Null,
    }
}

async fn handle_history(State(state): State<SharedState>) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    Json(json!({"history": app_state.history.iter().take(20).collect::<Vec<_>>()}))
}

/// `GET /recent` — "Continue watching" row: the distinct shows/movies played in
/// the last 14 days, most-recent first, deduped by show (fallback title). The
/// first slice of the spela-native watch tracker. History is newest-first, so
/// the first occurrence per show IS the most recent. (2026-07-13)
async fn handle_recent(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for e in &app.history {
        if e.watched_at < cutoff {
            continue;
        }
        // Clean the raw title/show (strips SxxExx + quality/release junk) so the
        // chip reads "Silo" / "American Psycho", not "Silo S03E01" / "American
        // Psyco (2000) 1080p" — and dedups shows whose history rows disagree on
        // whether `show` or a raw `title` was stored.
        let base = e.show.as_deref().unwrap_or(&e.title);
        let label = crate::search::clean_title_for_tmdb(base);
        let key = label.to_lowercase();
        if label.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        out.push(json!({
            "label": label,
            "query": label,
            "show": e.show,
            "season": e.season,
            "episode": e.episode,
            "imdb_id": e.imdb_id,
            "watched_at": e.watched_at,
        }));
        if out.len() >= 12 {
            break;
        }
    }
    Json(json!({ "recent": out }))
}

/// `GET /watched` — the spela-native watch-ledger (roadmap slice 2): everything
/// auto-marked watched (a play that reached ~completion), newest-first. Powers
/// the recommender's seen-check + a future watched/up-next view.
async fn handle_watched(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);
    // Attach the media type from the title-meta DISK cache — no network, no TMDB call.
    // A title's film-vs-series nature never changes, so once a title has been enriched
    // once its type is known forever, and the Rewatch view can split Films from Series
    // on first paint instead of shuffling rows between sections as they scroll into
    // view. Entries not yet cached simply carry no type and resolve lazily client-side.
    let meta: serde_json::Map<String, Value> = Some(user_file("watchlist_meta.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // Cache keys are "<kind>:<id-or-title:year>"; index by the title segment so a
    // ledger title can be looked up without knowing which kind it was cached under.
    // ALSO index by imdb id (2026-09-13). Every ledger row carries one since the
    // backfill, and `title_meta` caches under `i<imdb>` whenever it resolved by id —
    // which is the common case for anything reached from a row rather than typed into
    // the search box. Indexing only by title therefore missed those entries and left
    // the type unknown, so the row started in "Not yet identified" and jumped sections
    // the moment it scrolled into view.
    let mut by_imdb: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut by_title: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (k, v) in meta.iter() {
        let Some(mt) = v
            .get("data")
            .and_then(|d| d.get("media_type"))
            .and_then(|m| m.as_str())
        else {
            continue;
        };
        if let Some(rest) = k.split_once(':').map(|x| x.1) {
            // An imdb-keyed entry is `i<imdb>` with no further colon. Match the SHAPE
            // rather than the first letter: the old test skipped anything beginning
            // with `t` or `i`, which is a real-title prefix as often as a key prefix
            // and only ever worked because titles happen to be capitalised.
            if let Some(imdb) = rest.strip_prefix('i').filter(|r| r.starts_with("tt")) {
                by_imdb.insert(imdb.to_string(), mt.to_string());
                continue;
            }
            if rest.starts_with('t') && !rest.contains(':') {
                continue; // `t<tmdb-id>`, no title to index
            }
            let title = rest.rsplit_once(':').map(|x| x.0).unwrap_or(rest);
            if !title.is_empty() {
                by_title.insert(title.to_string(), mt.to_string());
            }
        }
    }
    let rows: Vec<Value> = app
        .watched
        .iter()
        .take(400)
        .map(|w| {
            let mut v = serde_json::to_value(w).unwrap_or_else(|_| json!({}));
            // imdb id first: it is an identity, where a cleaned title is a guess that
            // two different works can share.
            let key = crate::search::clean_title_for_tmdb(w.show.as_deref().unwrap_or(&w.title))
                .to_lowercase();
            let mt = w
                .imdb_id
                .as_deref()
                .filter(|i| !i.is_empty())
                .and_then(|i| by_imdb.get(i))
                .or_else(|| by_title.get(&key));
            if let Some(mt) = mt {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("media_type".into(), json!(mt));
                }
            }
            v
        })
        .collect();
    Json(json!({ "watched": rows }))
}

/// `GET /poster/{size}/{file}` — self-hosted TMDB poster proxy + disk cache.
/// Fetches `https://image.tmdb.org/t/p/{size}/{file}` ONCE, stores it under
/// `~/.config/spela/poster_cache/`, and serves it locally with immutable
/// year-long cache headers — so after the first view every device loads posters
/// from the LAN, not TMDB's CDN. SSRF-safe: host is hardcoded to TMDB, `size` is
/// allow-listed, `file` is a single charset-validated segment (no `/`, no `..`).
async fn handle_poster(
    AxumPath((size, file)): AxumPath<(String, String)>,
) -> axum::response::Response {
    // w1280 = the landscape backdrop size for the wide home rows (2026-08-06).
    const SIZES: &[&str] = &[
        "w92", "w154", "w185", "w342", "w500", "w780", "w1280", "original",
    ];
    let file_ok = !file.is_empty()
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        && !file.contains("..");
    if !SIZES.contains(&size.as_str()) || !file_ok {
        return (StatusCode::BAD_REQUEST, "bad poster path").into_response();
    }
    let ctype = if file.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    let Some(dir) = Some(user_file("poster_cache")) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let cached = dir.join(format!("{}_{}", size, file));
    if let Ok(bytes) = std::fs::read(&cached) {
        return serve_poster_bytes(bytes, ctype);
    }
    let url = format!("https://image.tmdb.org/t/p/{}/{}", size, file);
    let bytes = match poster_http_client().get(&url).send().await {
        Ok(resp) => match resp.error_for_status() {
            Ok(ok) => match ok.bytes().await {
                Ok(b) => b,
                Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
            },
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&cached, &bytes);
    serve_poster_bytes(bytes.to_vec(), ctype)
}

/// Shared, connection-pooled HTTP client for the poster proxy — built ONCE.
/// The old `reqwest::get()` constructed a fresh client per request, which
/// reloaded the OS TLS trust store + did a full DNS+TLS handshake every time
/// (~1s/miss, measured). Pooling reuses the TMDB connection across misses
/// (~100-150ms after warm-up).
fn poster_http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .pool_max_idle_per_host(8)
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn serve_poster_bytes(bytes: Vec<u8>, ctype: &'static str) -> axum::response::Response {
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

/// `POST /watched-add` — mark a movie/series watched from the search detail's
/// "Mark watched" button. Body `{title, imdb_id?}`. Show-level for a plain show
/// title (slug key), per-episode when the title carries SxxExx.
async fn handle_watched_add(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return Json(json!({"ok": false, "error": "missing title"}));
    }
    let imdb_id = body
        .get("imdb_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let mut app = AppState::load(&state.state_dir);
    let ok = app.mark_watched_auto(imdb_id, title);
    if ok {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({"ok": ok}))
}

/// `POST /watched-rate` {title, rating} — `1` loved · `0` fine · `-1` no · null clears.
/// One tap per title; the shelf reads it to curate, the recommender reads it for signal.
async fn handle_watched_rate(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return Json(json!({"ok": false, "error": "missing title"}));
    }
    let rating = body.get("rating").and_then(|v| v.as_i64()).map(|v| v as i8);
    let mut app = AppState::load(&state.state_dir);
    let n = app.rate_watched(&title, rating);
    if n > 0 {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({"ok": n > 0, "updated": n, "rating": rating}))
}

/// `POST /watched-backfill-ids` — fill the missing `imdb_id` on ledger entries.
///
/// Entries written title-only (the 2026-08-26 backfill of 36 titles from the taste
/// profile) carry no id, so every later lookup for them re-runs the ambiguous TITLE
/// search — the exact path that resolved Station Eleven to an unrelated 2013 film.
/// Storing the id once makes each of those lookups ID-FIRST and mismatch-proof.
/// Resolution goes through `title_meta` with `auto_kind`, so the media type is settled
/// by the shared scorer rather than guessed. Idempotent: entries that already have an
/// id are skipped, so this is safe to re-run whenever the ledger grows.
async fn handle_watched_backfill_ids(State(state): State<SharedState>) -> Json<Value> {
    let mut app = AppState::load(&state.state_dir);
    // Resolve ONE id per distinct title, then apply it to every row of that title
    // (a show has one row per episode, and they all share the same imdb id).
    let mut needed: Vec<String> = Vec::new();
    for w in &app.watched {
        if w.imdb_id.is_some() {
            continue;
        }
        let name = w.show.clone().unwrap_or_else(|| w.title.clone());
        if !needed.contains(&name) {
            needed.push(name);
        }
    }
    let mut resolved = 0usize;
    let mut rows = 0usize;
    let mut misses: Vec<String> = Vec::new();
    for name in &needed {
        let meta = state
            .search_engine
            .title_meta(name, false, true, None, None, None)
            .await;
        let Some(imdb) = meta.get("imdb_id").and_then(|v| v.as_str()) else {
            misses.push(name.clone());
            continue;
        };
        resolved += 1;
        let target = crate::search::clean_title_for_tmdb(name).to_lowercase();
        for w in app.watched.iter_mut() {
            if w.imdb_id.is_some() {
                continue;
            }
            let key = crate::search::clean_title_for_tmdb(w.show.as_deref().unwrap_or(&w.title))
                .to_lowercase();
            if key == target {
                w.imdb_id = Some(imdb.to_string());
                rows += 1;
            }
        }
    }
    if rows > 0 {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({
        "ok": true, "titles_needing_id": needed.len(),
        "resolved": resolved, "rows_updated": rows, "unresolved": misses
    }))
}

/// `POST /watched-remove` {title, imdb_id?, whole_show_only?} — undo a mark. A title
/// naming an episode drops that episode alone, a bare title every entry it has, and
/// `whole_show_only` the show-level mark while the episodes stay. The ledger was append-only until now, so a title marked watched by a
/// stray tap (or by a completion check firing against a bad duration on a
/// still-downloading file) could never be un-marked from the remote. Returns how
/// many entries went. 2026-08-25.
async fn handle_watched_remove(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return Json(json!({"ok": false, "error": "missing title"}));
    }
    let mut app = AppState::load(&state.state_dir);
    let imdb_id = body.get("imdb_id").and_then(|v| v.as_str());
    let removed = if body["whole_show_only"].as_bool() == Some(true) {
        app.unmark_whole_show(imdb_id, &title)
    } else {
        app.unmark_watched(imdb_id, &title)
    };
    if removed > 0 {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({"ok": removed > 0, "removed": removed}))
}

/// `GET /pending-watched` — sessions the Chromecast tracker (slice 5) detected
/// as completed on a house TV but that AREN'T yet confirmed as Fredrik's
/// (other people in the household use these TVs too). The web remote surfaces these on load with a
/// Yes/No prompt; only a Yes promotes one into the watched-ledger.
async fn handle_pending_watched(State(state): State<SharedState>) -> Json<Value> {
    let app = AppState::load(&state.state_dir);
    Json(json!({"pending": app.pending_watched}))
}

/// `POST /pending-watched/resolve` — `{key, watched:bool}`. Yes → mark_watched
/// (it WAS Fredrik); No → drop it + remember the dismissal so someone else's
/// binge of the same episode doesn't re-nag.
async fn handle_pending_watched_resolve(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let key = body
        .get("key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let watched = body
        .get("watched")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if key.is_empty() {
        return Json(json!({"ok": false, "error": "missing key"}));
    }
    let mut app = AppState::load(&state.state_dir);
    let found = app.resolve_pending(key, watched);
    if found {
        let _ = app.save(&state.state_dir);
    }
    Json(json!({"ok": found}))
}

/// 2026-07-13 (slice 5): background watch tracker. A tokio task on a fixed
/// cadence polls each house Chromecast's media status (READ-ONLY) across ALL
/// apps and STAGES near-complete Movie/TvShow sessions for Fredrik to confirm.
/// It never controls anything and never auto-marks (other people in the household watch these TVs)
/// — spela's OWN casts are excluded here (already tracked via
/// `save_position_smart`) by skipping content served from spela's own stream.
fn spawn_chromecast_tracker(state: SharedState) {
    if !state.config.auto_track_chromecasts {
        tracing::info!("chromecast watch-tracker: disabled (auto_track_chromecasts=false)");
        return;
    }
    let poll = state.config.auto_track_poll_secs.max(15);
    tracing::info!("chromecast watch-tracker: enabled (poll every {}s)", poll);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(poll));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            // Resolve targets under a brief cast-lock, then probe OFF the lock
            // (a hung Chromecast connection must never block do_play's casts).
            let tracker_state = state.clone();
            let targets = tokio::task::spawn_blocking(move || {
                let mut cast = lock_recover(&tracker_state.cast);
                cast.resolve_track_targets(
                    &tracker_state.config.auto_track_devices,
                    &tracker_state.config.default_device,
                )
            })
            .await
            .unwrap_or_default();
            if targets.is_empty() {
                continue;
            }
            let observations = tokio::task::spawn_blocking(move || {
                let mut all = Vec::new();
                for (name, ip, port) in targets {
                    all.extend(cast::probe_device_media(&name, &ip, port));
                }
                all
            })
            .await
            .unwrap_or_default();
            process_chromecast_observations(&state, observations);
        }
    });
}

/// Stage the trackable, near-complete, non-spela observations for confirmation.
/// Observe-first: every observation is logged at INFO so per-app metadata shapes
/// (Netflix reports little; Disney/YouTube report well) are learned in prod.
fn process_chromecast_observations(state: &SharedState, obs: Vec<crate::cast::ObservedPlayback>) {
    let stream_host = state.config.stream_host.to_lowercase();
    let mut to_stage: Vec<crate::cast::ObservedPlayback> = Vec::new();
    for o in &obs {
        tracing::info!(
            "cc-track: {} app={} kind={} state={} {:.0}/{:.0}s '{}'",
            o.device,
            o.app_id,
            o.kind,
            o.player_state,
            o.current_time,
            o.duration,
            o.title
        );
        if o.kind == "other" || o.duration <= 0.0 || o.title.trim().is_empty() {
            continue;
        }
        if o.current_time / o.duration < HWM_CLEAR_FRACTION {
            continue; // only a near-complete session counts as "watched"
        }
        // Skip spela's OWN casts — those are provably Fredrik's and already
        // tracked via save_position_smart. Spela serves HLS from its own stream
        // host on :7890 with a `/hls/` path; anything else is an external app.
        let cid = o.content_id.to_lowercase();
        let is_spela_own = cid.contains("/hls/")
            || cid.contains(":7890")
            || (!stream_host.is_empty() && cid.contains(&stream_host));
        if is_spela_own {
            continue;
        }
        to_stage.push(o.clone());
    }
    if to_stage.is_empty() {
        return;
    }
    let mut app = AppState::load(&state.state_dir);
    let mut changed = false;
    for o in to_stage {
        if app.stage_pending_watch(
            o.title.clone(),
            o.series.clone(),
            o.season,
            o.episode,
            o.device.clone(),
        ) {
            tracing::info!(
                "cc-track: staged '{}' from {} for confirmation",
                o.title,
                o.device
            );
            changed = true;
        }
    }
    if changed {
        let _ = app.save(&state.state_dir);
    }
}

/// `GET /watchlist` — the to-watch list (roadmap slice 3, recommender arsenal).
/// Reads the USER-LOCAL `~/.config/spela/watchlist.json` (seeded from the RT
/// import; curated by the Claude/CC harness). Personal data lives outside the
/// public repo. Returns an empty list if the file is absent.
async fn handle_watchlist(State(state): State<SharedState>) -> Json<Value> {
    let path = Some(user_file("watchlist.json"));
    let mut root = path
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({"movies": [], "series": []}));
    // Exclude what's been watched: flag any entry whose cleaned title the ledger
    // counts as watched — the "Mark watched" button, Chromecast-confirms, and
    // auto-track ALL land there, so this is the one place that makes them all
    // drop out of To-Watch. The To-Watch view's existing `!watched` filter then
    // hides them; the list's own hardcoded `watched:true` flags are preserved.
    //
    // A film hides on one entry, a SERIES only past an episode threshold — see
    // `AppState::hidden_watched_shows`. Before that (2026-08-25) one sampled
    // episode hid an entire series from the list.
    let app = AppState::load(&state.state_dir);
    let seen = app.hidden_watched_shows();
    if !seen.is_empty() {
        for key in ["movies", "series"] {
            if let Some(arr) = root.get_mut(key).and_then(|v| v.as_array_mut()) {
                for e in arr.iter_mut() {
                    if e.get("watched").and_then(|v| v.as_bool()) == Some(true) {
                        continue;
                    }
                    let cleaned = e
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(|t| crate::search::clean_title_for_tmdb(t).to_lowercase());
                    if let Some(c) = cleaned {
                        if seen.contains(&c) {
                            if let Some(obj) = e.as_object_mut() {
                                obj.insert("watched".into(), Value::Bool(true));
                            }
                        }
                    }
                }
            }
        }
    }
    let cache = load_title_meta_cache();
    for (key, kind) in [("movies", "movie"), ("series", "tv")] {
        if let Some(arr) = root.get_mut(key).and_then(|v| v.as_array_mut()) {
            attach_cached_scores(arr, Some(kind), &cache);
        }
    }
    Json(root)
}

/// The `/title-meta` cache slot for a request. Shared by the handler and by the lists
/// that attach cached scores before sending, so both always agree on the slot.
///
/// Collision-free: two same-title different-year titles (The Curse 2023 vs 1999) must NOT
/// share a slot, so it keys on an id when known, else title + year. An `auto` request
/// must not share a slot with a typed one, because the resolved kind is not known until
/// after the lookup, and a wrong-kind hit is the bug that separation fixes.
fn title_meta_cache_key(
    kind: &str,
    title: &str,
    tmdb_id: Option<u64>,
    imdb_id: Option<&str>,
    year: Option<u32>,
) -> String {
    let id_key = tmdb_id
        .map(|t| format!("t{t}"))
        .or_else(|| imdb_id.map(|i| format!("i{i}")))
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                title.to_lowercase(),
                year.map(|y| y.to_string()).unwrap_or_default()
            )
        });
    format!("{kind}:{id_key}")
}

fn title_meta_cache_path() -> Option<std::path::PathBuf> {
    Some(user_file("watchlist_meta.json"))
}

fn load_title_meta_cache() -> serde_json::Map<String, Value> {
    title_meta_cache_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Put each entry's cached critic score into the list itself, so the page paints in its
/// final order instead of asking for ~130 scores one by one and re-sorting as they
/// arrive. Reads only the cache; a title with no cached score is left as it was.
///
/// The slot is derived exactly as the page derives its own request: kind from
/// `default_kind` (the watchlist's own series/movies split) or else the entry's
/// `media_type`, the entry's own ids, and its year. Writes `rt` (what the page sorts by),
/// `rt_score` (what the Recommended row prints at first paint) and `meta` (the cached
/// poster, year, genres, runtime and the rest, so the row asks for nothing more).
fn attach_cached_scores(
    entries: &mut [Value],
    default_kind: Option<&str>,
    cache: &serde_json::Map<String, Value>,
) {
    for e in entries.iter_mut() {
        let Some(obj) = e.as_object_mut() else {
            continue;
        };
        let title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if title.is_empty() {
            continue;
        }
        let kind = default_kind.unwrap_or_else(|| {
            if obj.get("media_type").and_then(|v| v.as_str()) == Some("tv") {
                "tv"
            } else {
                "movie"
            }
        });
        let tmdb_id = obj
            .get("tmdb_id")
            .and_then(|v| v.as_u64())
            .filter(|v| *v > 0);
        let imdb_id = obj
            .get("imdb_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let year = obj.get("year").and_then(|v| match v {
            Value::Number(n) => n.as_u64().map(|y| y as u32),
            Value::String(s) => s.get(..4).unwrap_or(s.as_str()).parse::<u32>().ok(),
            _ => None,
        });
        let key = title_meta_cache_key(kind, &title, tmdb_id, imdb_id.as_deref(), year);
        let Some(data) = cache.get(&key).and_then(|h| h.get("data")) else {
            continue;
        };
        // The whole cached card, minus the long synopsis the rows never show, so a row
        // needs no lookup of its own for its poster, year, genres or runtime.
        let mut meta = data.clone();
        if let Some(m) = meta.as_object_mut() {
            m.remove("overview");
        }
        obj.insert("meta".into(), meta);
        let Some(rt) = data.get("rt").and_then(|v| v.as_i64()) else {
            continue;
        };
        obj.insert("rt".into(), json!(rt));
        obj.insert("rt_score".into(), json!(rt));
    }
}

/// Payload version of a `/title-meta` cache entry. BUMP whenever its response shape
/// gains or changes a field (see the note in `handle_title_meta`).
const TITLE_META_PAYLOAD_V: u64 = 6;

/// Cache entries older than this are refreshed by the nightly job, ten days before the
/// handler's own 30-day TTL would make a visitor wait for the lookup.
const TITLE_META_REFRESH_AFTER_SECS: u64 = 20 * 24 * 3600;

/// The request the page would send for one list entry, so the nightly job fills exactly
/// the cache slot the page reads.
fn title_meta_query(entry: &Value, kind: &str) -> std::collections::HashMap<String, String> {
    let mut q = std::collections::HashMap::new();
    let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("");
    q.insert("title".into(), title.to_string());
    if kind == "tv" {
        q.insert("tv".into(), "1".into());
    }
    if let Some(t) = entry
        .get("tmdb_id")
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0)
    {
        q.insert("tmdb_id".into(), t.to_string());
    }
    if let Some(i) = entry
        .get("imdb_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q.insert("imdb_id".into(), i.to_string());
    }
    match entry.get("year") {
        Some(Value::Number(n)) => {
            q.insert("year".into(), n.to_string());
        }
        Some(Value::String(s)) if !s.is_empty() => {
            q.insert("year".into(), s.clone());
        }
        _ => {}
    }
    q
}

/// Is the cached entry for this request missing, from an older payload shape, or past
/// the refresh age?
fn title_meta_needs_refresh(
    cache: &serde_json::Map<String, Value>,
    query: &std::collections::HashMap<String, String>,
    kind: &str,
    now: u64,
) -> bool {
    let key = title_meta_cache_key(
        kind,
        query.get("title").map(String::as_str).unwrap_or(""),
        query.get("tmdb_id").and_then(|s| s.parse().ok()),
        query.get("imdb_id").map(String::as_str),
        query
            .get("year")
            .and_then(|s| s.get(..4).unwrap_or(s.as_str()).parse().ok()),
    );
    let Some(hit) = cache.get(&key) else {
        return true;
    };
    let current = hit.get("_v").and_then(|v| v.as_u64()) == Some(TITLE_META_PAYLOAD_V);
    let age_ok = hit
        .get("_ts")
        .and_then(|v| v.as_u64())
        .is_some_and(|ts| now.saturating_sub(ts) < TITLE_META_REFRESH_AFTER_SECS);
    !(current && age_ok)
}

/// Keep the score cache warm, so opening To Watch never waits for a lookup and the list
/// arrives with its scores already in it. Runs once a day: every unwatched title on the
/// watchlist and in Recommended whose entry is missing or older than 20 days is looked
/// up again, one at a time, with a pause between lookups (TMDB and MDBList are shared
/// with everything else on the key).
async fn refresh_title_meta_cache(state: &SharedState) {
    let mut wanted: Vec<(Value, &'static str)> = Vec::new();
    if let Some(root) = Some(user_file("watchlist.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        for (key, kind) in [("series", "tv"), ("movies", "movie")] {
            for e in root
                .get(key)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                if e.get("watched").and_then(|v| v.as_bool()) != Some(true) {
                    wanted.push((e.clone(), kind));
                }
            }
        }
    }
    let app = AppState::load(&state.state_dir);
    for p in crate::recommendations::load().picks {
        if !app.has_seen(p.imdb_id.as_deref(), &p.title) {
            let kind = if p.media_type == "tv" { "tv" } else { "movie" };
            wanted.push((serde_json::to_value(&p).unwrap_or(Value::Null), kind));
        }
    }
    let cache = load_title_meta_cache();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut refreshed = 0usize;
    for (entry, kind) in &wanted {
        let query = title_meta_query(entry, kind);
        if query.get("title").is_none_or(|t| t.is_empty())
            || !title_meta_needs_refresh(&cache, &query, kind, now)
        {
            continue;
        }
        let _ = handle_title_meta(State(state.clone()), Query(query)).await;
        refreshed += 1;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    tracing::info!(
        "title-meta refresh: {} of {} titles looked up again",
        refreshed,
        wanted.len()
    );
}

/// `GET /title-meta?title=X&tv=1` — poster URL + release year for a watchlist
/// title, TMDB-looked-up and DISK-CACHED (`~/.config/spela/watchlist_meta.json`)
/// so the To-Watch view's per-row lazy fetches hit TMDB once per title, then
/// serve instantly. Gives each row a poster background + the year (slice 5).
async fn handle_title_meta(
    State(state): State<SharedState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let title = q.get("title").cloned().unwrap_or_default();
    let media = q.get("media_type").map(|s| s.as_str()).unwrap_or("");
    // `media_type=auto` = the caller genuinely does not know (the watch-ledger: a show
    // marked at SHOW level carries no `SxxExx` to infer from). Distinct from OMITTING the
    // hint, which has always meant "movie" and must keep meaning that for existing callers.
    let auto_kind = media == "auto";
    let is_tv =
        q.get("tv").map(|v| v == "1").unwrap_or(false) || matches!(media, "tv" | "series" | "show");
    // ID-first inputs the caller (rec / search result) may already know — resolving by
    // these is mismatch-proof.
    let tmdb_id = q
        .get("tmdb_id")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v > 0);
    let imdb_id = q
        .get("imdb_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let year = q
        .get("year")
        .and_then(|s| s.get(..4).unwrap_or(s.as_str()).parse::<u32>().ok());
    if title.trim().is_empty() && tmdb_id.is_none() && imdb_id.is_none() {
        return Json(json!({}));
    }
    // Collision-free cache key: two same-title different-year titles (The Curse 2023 vs
    // 1999) must NOT share a slot. Key on an id when known, else title + year.
    let cache_key = title_meta_cache_key(
        if auto_kind {
            "auto"
        } else if is_tv {
            "tv"
        } else {
            "movie"
        },
        &title,
        tmdb_id,
        imdb_id.as_deref(),
        year,
    );
    let path = Some(user_file("watchlist_meta.json"));
    let mut cache: serde_json::Map<String, Value> = path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // 30-day TTL so posters (TMDB re-uploads), year-ranges (new seasons air),
    // and series status refresh. Entries are {_ts, data}; the old flat format
    // has no _ts → treated stale → re-fetched into the new rich format.
    const TTL_SECS: u64 = 30 * 24 * 3600;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // PAYLOAD VERSION. The TTL alone cannot express "this entry predates a field we
    // now return" — an entry cached before `backdrop_url` (and later `trailer_key`)
    // stayed "fresh" for 30 days while silently missing the very key the UI reads, so
    // the feature looked broken on every already-cached title. That was first patched
    // with a bespoke `has_backdrop` check; versioning replaces it, so the NEXT field
    // added to `title_meta` costs one bumped integer instead of another one-off probe.
    // BUMP THIS whenever title_meta's response shape gains or changes a field.
    const PAYLOAD_V: u64 = TITLE_META_PAYLOAD_V;
    if let Some(hit) = cache.get(&cache_key) {
        let fresh = hit
            .get("_ts")
            .and_then(|v| v.as_u64())
            .is_some_and(|ts| now.saturating_sub(ts) < TTL_SECS);
        let current_shape = hit.get("_v").and_then(|v| v.as_u64()) == Some(PAYLOAD_V);
        if fresh && current_shape {
            if let Some(data) = hit.get("data") {
                let mut d = data.clone();
                attach_show_note(&mut d, &title);
                return Json(d);
            }
        }
    }
    let data = state
        .search_engine
        .title_meta(&title, is_tv, auto_kind, tmdb_id, imdb_id.as_deref(), year)
        .await;
    cache.insert(
        cache_key,
        json!({"_ts": now, "_v": PAYLOAD_V, "data": data.clone()}),
    );
    if let Some(p) = path {
        let _ = std::fs::write(&p, serde_json::to_string(&cache).unwrap_or_default());
    }
    let mut data = data;
    attach_show_note(&mut data, &title);
    Json(data)
}

/// Layer the hand-written intel note onto a title-meta response.
///
/// Deliberately applied AFTER the cache on both paths rather than being stored in it.
/// The cached payload holds slow-moving facts — poster, genres, runtime, trailer — and
/// carries a 30-day TTL. A note about how a season is landing, or whether a renewal is
/// expected, is exactly the kind of thing that would be wrong a month later, and a stale
/// note that reads as current is worse than none. Reading it costs a local file read.
fn attach_show_note(data: &mut Value, title: &str) {
    let imdb = data.get("imdb_id").and_then(|v| v.as_str());
    let notes = crate::show_notes::load();
    if let Some(n) = notes.get(imdb, title) {
        if let Some(obj) = data.as_object_mut() {
            obj.insert("note".into(), json!(n.note));
            obj.insert("note_as_of".into(), json!(n.as_of));
            obj.insert("note_source".into(), json!(n.source));
        }
    }
}

/// `GET /show-notes` — the whole store, for the harness that writes it.
async fn handle_show_notes() -> Json<Value> {
    Json(serde_json::to_value(crate::show_notes::load()).unwrap_or_else(|_| json!({})))
}

/// `POST /show-notes` — write one or many notes. Body is either
/// `{key, note, as_of?, source?}` or `{notes: {key: {note, as_of?, source?}, ...}}`.
/// A key beginning `tt` is an IMDb id; anything else is normalized as a title. An empty
/// note clears that entry, so the same endpoint retires stale intel.
async fn handle_show_notes_set(Json(body): Json<Value>) -> Json<Value> {
    let mut store = crate::show_notes::load();
    let mut wrote = 0usize;
    if let Some(map) = body.get("notes").and_then(|v| v.as_object()) {
        for (k, v) in map {
            let n: crate::show_notes::ShowNote = match serde_json::from_value(v.clone()) {
                Ok(n) => n,
                Err(_) => continue,
            };
            store.set(k, n);
            wrote += 1;
        }
    } else if let Some(k) = body.get("key").and_then(|v| v.as_str()) {
        let n = crate::show_notes::ShowNote {
            note: body
                .get("note")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            as_of: body.get("as_of").and_then(|v| v.as_str()).map(String::from),
            source: body
                .get("source")
                .and_then(|v| v.as_str())
                .map(String::from),
        };
        store.set(k, n);
        wrote = 1;
    }
    match crate::show_notes::save(&store) {
        Ok(_) => Json(json!({"ok": true, "wrote": wrote, "total": store.notes.len()})),
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

/// Where the titles already offered as a pick are kept, so no pick repeats.
fn picks_offered_path() -> Option<std::path::PathBuf> {
    Some(user_file("picks_offered.json"))
}

fn load_picks_offered() -> Vec<Value> {
    picks_offered_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
}

fn record_pick_offered(title: &str, is_tv: bool) {
    let mut all = load_picks_offered();
    all.push(json!({
        "title": title,
        "media_type": if is_tv { "tv" } else { "movie" },
        "at": chrono::Utc::now().to_rfc3339(),
    }));
    let keep = all.len().saturating_sub(400);
    let all: Vec<Value> = all.into_iter().skip(keep).collect();
    if let Some(p) = picks_offered_path() {
        let _ = std::fs::write(p, serde_json::to_string_pretty(&all).unwrap_or_default());
    }
}

/// Why a call to the model failed, in words he can act on.
fn pick_api_error(status: reqwest::StatusCode, body: &str) -> (String, String) {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(String::from))
        .unwrap_or_default();
    match status.as_u16() {
        401 | 403 => (
            "key_rejected".into(),
            "Anthropic rejected spela's key.".into(),
        ),
        402 => ("out_of_credit".into(), "The API credit is used up.".into()),
        429 | 529 => (
            "busy".into(),
            "Anthropic is busy, try again in a minute.".into(),
        ),
        400 if msg.to_lowercase().contains("credit") => {
            ("out_of_credit".into(), "The API credit is used up.".into())
        }
        _ => (
            "api_error".into(),
            format!("Anthropic answered {status}: {msg}"),
        ),
    }
}

/// One conversation with the model: send, and while it pauses (a long search turn), send
/// its own reply back so it can finish. Returns the answer text and the dollars spent.
async fn ask_for_pick(
    key: &str,
    system: &str,
    user: &str,
) -> Result<(String, f64), (String, String)> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(150))
        .build()
        .map_err(|e| ("api_error".to_string(), e.to_string()))?;
    let mut messages = vec![json!({"role": "user", "content": user})];
    let mut spent = 0.0;
    for _ in 0..3 {
        let resp = client
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&pick::request_body(system, &messages))
            .send()
            .await
            .map_err(|e| {
                (
                    "api_error".to_string(),
                    format!("Could not reach Anthropic: {e}"),
                )
            })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(pick_api_error(status, &text));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ("api_error".to_string(), format!("Unreadable answer: {e}")))?;
        spent += pick::cost_usd(&v["usage"]);
        let content = v["content"].as_array().cloned().unwrap_or_default();
        if v["stop_reason"] == "pause_turn" {
            messages.push(json!({"role": "assistant", "content": content}));
            continue;
        }
        return Ok((pick::reply_text(&content), spent));
    }
    Err(("api_error".into(), "The search ran too long.".into()))
}

// ---- The "New, 90%+ on Rotten Tomatoes" list (the pure half is fresh.rs) ----

const FRESH_MAX_AGE_SECS: u64 = 20 * 3600;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A file beside config.toml (`SPELA_CONFIG_DIR` moves it, which keeps tests off the real one).
fn user_file(name: &str) -> PathBuf {
    Config::config_path()
        .parent()
        .map(|p| p.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn load_fresh() -> fresh::FreshStore {
    std::fs::read_to_string(user_file("fresh_picks.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn load_fresh_dismissed() -> std::collections::BTreeSet<String> {
    std::fs::read_to_string(user_file("fresh_dismissed.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Write whole or not at all, so a restart mid-write cannot leave half a list.
fn save_fresh_json<T: serde::Serialize>(name: &str, value: &T) -> bool {
    let path = user_file(name);
    let tmp = path.with_extension("tmp");
    let written = serde_json::to_vec_pretty(value)
        .ok()
        .is_some_and(|bytes| std::fs::write(&tmp, bytes).is_ok())
        && std::fs::rename(&tmp, &path).is_ok();
    if !written {
        tracing::warn!("fresh picks: could not write {}", path.display());
    }
    written
}

/// What is already his: watched, saved, recommended or followed.
struct KnownTitles {
    app: AppState,
    listed: std::collections::HashSet<String>,
}

impl KnownTitles {
    fn load(state: &SharedState) -> Self {
        let mut listed: Vec<String> = Vec::new();
        if let Some(root) = std::fs::read_to_string(user_file("watchlist.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            for key in ["movies", "series"] {
                listed.extend(
                    root.get(key)
                        .and_then(|v| v.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e["title"].as_str().map(String::from)),
                );
            }
        }
        listed.extend(
            crate::recommendations::load()
                .picks
                .into_iter()
                .map(|p| p.title),
        );
        listed.extend(crate::following::load().shows.into_iter().map(|s| s.title));
        Self {
            app: AppState::load(&state.state_dir),
            listed: listed.iter().map(|t| pick::norm_title(t)).collect(),
        }
    }

    fn has(&self, title: &str, imdb_id: Option<&str>) -> bool {
        self.listed.contains(&pick::norm_title(title)) || self.app.has_seen(imdb_id, title)
    }
}

/// Gather new releases and their scores, look the good ones up, ask the decision model
/// how well each fits, and store the lot. An `Err` leaves the previous list standing.
async fn refresh_fresh_picks(state: &SharedState) -> Result<usize, String> {
    let engine = &state.search_engine;
    let today = chrono::Local::now().date_naive();
    let known = KnownTitles::load(state);
    let mut items: Vec<fresh::FreshItem> = Vec::new();
    for is_tv in [false, true] {
        let filters = fresh::discover_filters(is_tv, today);
        let ids = engine
            .discover_ids(is_tv, &filters, fresh::DISCOVER_PAGES)
            .await?;
        let scores = engine.mdblist_batch(is_tv, &ids).await?;
        for scored in fresh::well_scored(&scores, is_tv) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let Some(m) = engine.fresh_details(scored.tmdb_id, is_tv).await else {
                continue;
            };
            // Not worth the further lookups when it is already his or never wanted.
            if fresh::is_unwanted_kind(&m.genres) || known.has(&m.title, m.imdb_id.as_deref()) {
                continue;
            }
            let (since, window) = if is_tv {
                (Some(m.date.clone()), fresh::SERIES_WINDOW_DAYS)
            } else {
                let home = match m.released_home.clone() {
                    Some(day) => Some(day),
                    None => engine.mdblist_digital_date(scored.tmdb_id).await,
                };
                (home, fresh::FILM_WINDOW_DAYS)
            };
            // A film with no known day at home is left out: it may only be in cinemas.
            let Some(since) =
                since.and_then(|d| chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
            else {
                continue;
            };
            if !fresh::within(since, today, window) {
                continue;
            }
            items.push(fresh::FreshItem {
                tmdb_id: m.tmdb_id,
                media_type: if is_tv { "tv" } else { "movie" }.into(),
                year: m.date.get(0..4).and_then(|y| y.parse().ok()),
                title: m.title,
                rt: scored.rt,
                rt_url: scored.rt_url,
                date: since.format("%Y-%m-%d").to_string(),
                imdb_id: m.imdb_id,
                genres: m.genres,
                original_language: m.original_language,
                overview: m.overview,
                people: m.people,
                poster_url: m.poster_url,
                backdrop_url: m.backdrop_url,
                fit: None,
            });
        }
    }
    if items.is_empty() {
        return Err("no new title with a high enough score was found".into());
    }
    ask_fit(&known.app, &mut items).await;
    fresh::sort_items(&mut items, today);
    let items = fresh::trim_per_kind(items);
    let count = items.len();
    let store = fresh::FreshStore {
        fetched_at: unix_now(),
        items,
        last_error: None,
    };
    if !save_fresh_json("fresh_picks.json", &store) {
        return Err("the list could not be saved".into());
    }
    Ok(count)
}

/// Fill in `fit` from the decision model. Without its key or a taste profile the list is
/// ordered by score instead (`fresh::sort_items`).
async fn ask_fit(app: &AppState, items: &mut [fresh::FreshItem]) {
    let Some(key) = std::env::var("SUBQ_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    else {
        tracing::info!("fresh picks: no SUBQ_API_KEY, ordering by score");
        return;
    };
    let mut loved: Vec<String> = Vec::new();
    for w in app.watched.iter().filter(|w| w.rating == Some(1)) {
        let name = w
            .show
            .clone()
            .unwrap_or_else(|| crate::search::clean_title_for_tmdb(&w.title));
        if !loved.contains(&name) {
            loved.push(name);
        }
    }
    let Some(taste) = std::fs::read_to_string(user_file("taste_profile.md"))
        .ok()
        .and_then(|p| fresh::taste_text(&p, &loved))
    else {
        tracing::info!("fresh picks: no taste profile, ordering by score");
        return;
    };
    let client = reqwest::Client::new();
    for item in items.iter_mut() {
        let sent = client
            .post(fresh::SNAP_URL)
            .bearer_auth(&key)
            .json(&fresh::fit_request(&taste, item))
            .timeout(std::time::Duration::from_secs(20))
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {
                item.fit = r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| fresh::fit_from_reply(&v));
            }
            // A refused key or an empty account fails every title the same way.
            Ok(r) => {
                tracing::warn!("fresh picks: the decision model answered {}", r.status());
                return;
            }
            Err(e) => tracing::warn!("fresh picks: the decision model: {e}"),
        }
    }
}

/// `GET /fresh`: the stored list, minus what he has since watched, saved or dismissed.
async fn handle_fresh(State(state): State<SharedState>) -> Json<Value> {
    let store = load_fresh();
    let known = KnownTitles::load(&state);
    let dismissed = load_fresh_dismissed();
    let items: Vec<&fresh::FreshItem> = store
        .items
        .iter()
        .filter(|i| !dismissed.contains(&i.key()) && !known.has(&i.title, i.imdb_id.as_deref()))
        .collect();
    let sorted_by = if items.iter().any(|i| i.fit.is_some()) {
        "taste"
    } else {
        "score"
    };
    Json(json!({
        "items": items,
        "fetched_at": store.fetched_at,
        "error": store.last_error,
        "sorted_by": sorted_by,
    }))
}

#[derive(Deserialize)]
struct FreshDismissRequest {
    /// `FreshItem::key`, e.g. "movie:123".
    key: String,
    #[serde(default)]
    undo: bool,
}

/// `POST /fresh/dismiss` {key, undo?}: "not for me", kept across refreshes.
async fn handle_fresh_dismiss(Json(req): Json<FreshDismissRequest>) -> Json<Value> {
    let mut dismissed = load_fresh_dismissed();
    if req.undo {
        dismissed.remove(&req.key);
    } else {
        dismissed.insert(req.key);
    }
    Json(json!({"ok": save_fresh_json("fresh_dismissed.json", &dismissed)}))
}

/// `POST /pick/next` — one new pick, chosen from his taste profile and live web searches by
/// Claude Haiku (the plan's API credit, key `SPELA_ANTHROPIC_API_KEY`), then checked here:
/// it must resolve on TMDB and must not be seen, listed, recommended or offered before.
/// Adds nothing to any list; the page offers that. Returns `{ok, pick, cost_usd}` where
/// `pick` is the usual title-meta card (poster, year, genres, runtime, critic score,
/// trailer) plus the model's `why` line, or `{ok:false, error, message}`.
async fn handle_pick_next(State(state): State<SharedState>) -> Json<Value> {
    let fail =
        |error: &str, message: &str| Json(json!({"ok": false, "error": error, "message": message}));
    let Some(key) = std::env::var("SPELA_ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    else {
        return fail(
            "no_key",
            "spela has no Anthropic key yet (SPELA_ANTHROPIC_API_KEY on Darwin).",
        );
    };
    let Some(profile_full) = Some(user_file("taste_profile.md"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .filter(|s| !s.trim().is_empty())
    else {
        return fail("no_profile", "spela has no taste profile on this machine.");
    };
    let profile = pick::solo_profile(&profile_full);

    let app = AppState::load(&state.state_dir);
    let mut ctx = pick::PickContext {
        today: chrono::Local::now().format("%Y-%m-%d").to_string(),
        ..Default::default()
    };
    let mut seen_names: Vec<String> = Vec::new();
    let mut ledger: Vec<&crate::state::WatchedEntry> = app.watched.iter().collect();
    ledger.sort_by_key(|w| std::cmp::Reverse(w.watched_at));
    for w in ledger {
        let name = w
            .show
            .clone()
            .unwrap_or_else(|| crate::search::clean_title_for_tmdb(&w.title));
        if seen_names
            .iter()
            .any(|n| pick::norm_title(n) == pick::norm_title(&name))
        {
            continue;
        }
        match w.rating {
            Some(1) => ctx.loved.push(name.clone()),
            Some(-1) => ctx.not_for_me.push(name.clone()),
            _ => {}
        }
        if ctx.recent.len() < 25 {
            ctx.recent.push(name.clone());
        }
        seen_names.push(name);
    }
    let mut exclude: Vec<String> = seen_names.clone();
    if let Some(root) = Some(user_file("watchlist.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        for key in ["movies", "series"] {
            for e in root
                .get(key)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(t) = e.get("title").and_then(|v| v.as_str()) {
                    exclude.push(t.to_string());
                }
            }
        }
    }
    exclude.extend(
        crate::recommendations::load()
            .picks
            .into_iter()
            .map(|p| p.title),
    );
    exclude.extend(
        load_picks_offered()
            .iter()
            .filter_map(|o| o["title"].as_str().map(String::from)),
    );

    let mut spent = 0.0;
    for _attempt in 0..3 {
        ctx.exclude = exclude.clone();
        let (system, user) = pick::build_prompt(&profile, &ctx);
        let (text, cost) = match ask_for_pick(&key, &system, &user).await {
            Ok(r) => r,
            Err((code, msg)) => return fail(&code, &msg),
        };
        spent += cost;
        let Some(draft) = pick::extract_pick(&text) else {
            return fail("no_pick", "The model gave no usable pick.");
        };
        let excluded: std::collections::HashSet<String> =
            exclude.iter().map(|t| pick::norm_title(t)).collect();
        if pick::is_excluded(&[&draft.title], &excluded) {
            exclude.push(draft.title.clone());
            continue;
        }
        let meta = state
            .search_engine
            .title_meta(&draft.title, draft.is_tv, false, None, None, draft.year)
            .await;
        let resolved = meta
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let resolved = resolved.as_str();
        if meta.get("tmdb_id").is_none() || resolved.is_empty() {
            // Not a title TMDB knows: a mis-remembered name. Try again without it.
            exclude.push(draft.title.clone());
            continue;
        }
        let imdb = meta
            .get("imdb_id")
            .and_then(|v| v.as_str())
            .map(String::from);
        if pick::is_excluded(&[resolved], &excluded) || app.has_seen(imdb.as_deref(), resolved) {
            exclude.push(draft.title.clone());
            exclude.push(resolved.to_string());
            continue;
        }
        record_pick_offered(resolved, draft.is_tv);
        let mut card = meta;
        if let Some(obj) = card.as_object_mut() {
            obj.insert("why".into(), json!(draft.why));
            if let Some(ov) = obj.get("overview").and_then(|v| v.as_str()) {
                let short: String = if ov.chars().count() > 260 {
                    format!("{}…", ov.chars().take(257).collect::<String>().trim_end())
                } else {
                    ov.to_string()
                };
                obj.insert("overview".into(), json!(short));
            }
        }
        tracing::info!(
            "pick: offered {:?} (cost ${:.4}, {} attempt(s) used)",
            resolved,
            spent,
            _attempt + 1
        );
        return Json(json!({"ok": true, "pick": card, "cost_usd": spent}));
    }
    fail(
        "no_pick",
        "Could not find a pick he has not seen, after three tries.",
    )
}

/// `POST /watchlist` — add a title to the to-watch list from the UI (grow it
/// beyond the RT seed). Body `{title, type:"series"|"movie"}`. Appends to the
/// SPELA-HOST `~/.config/spela/watchlist.json` (spela reads+writes its own host's
/// file — no Mac-sync issue). Dedup by case-insensitive title. Marks source:"user".
async fn handle_watchlist_add(Json(body): Json<Value>) -> Json<Value> {
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if title.is_empty() {
        return Json(json!({"ok": false, "error": "missing title"}));
    }
    let is_series = body.get("type").and_then(|v| v.as_str()) == Some("series");
    let Some(path) = Some(user_file("watchlist.json")) else {
        return Json(json!({"ok": false, "error": "no home dir"}));
    };
    let mut root: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"movies": [], "series": []}));
    let arr_key = if is_series { "series" } else { "movies" };
    let arr = root.get_mut(arr_key).and_then(|v| v.as_array_mut());
    let Some(arr) = arr else {
        return Json(json!({"ok": false, "error": "bad watchlist shape"}));
    };
    let exists = arr.iter().any(|e| {
        e.get("title")
            .and_then(|v| v.as_str())
            .map(|t| t.eq_ignore_ascii_case(title))
            .unwrap_or(false)
    });
    if exists {
        return Json(json!({"ok": true, "added": false, "reason": "already on list"}));
    }
    arr.push(json!({"title": title, "source": "user"}));
    match serde_json::to_string_pretty(&root)
        .ok()
        .and_then(|s| std::fs::write(&path, s).ok())
    {
        Some(_) => Json(json!({"ok": true, "added": true})),
        None => Json(json!({"ok": false, "error": "write failed"})),
    }
}

/// `GET /library` — aggregated curated-library browse for the web-remote
/// "My Library" grid (web-remote US-3 / T-3).
///
/// Fans out to: (1) this host's local `config.library_dirs()` via
/// `library_origin::enumerate_library` (the curated collection — NOT
/// `media_dir`, which is the transient 10 GB torrent cache), then
/// (2) every `config.remote_origins` `/library/list`.
///
/// Remote fan-out reuses the **v3.6.3 cold-origin pattern verbatim**
/// (the same shape as the load-bearing `do_play` block ~L910): a 2 s
/// liveness ping to `/library/stream?h=<sentinel>` (serve-library
/// answers ~1 ms WITHOUT touching the library FS) distinguishes "origin
/// DOWN" from "origin UP, USB HDD spinning up", followed by a GENEROUS
/// 25 s `/library/list` timeout so a cold drive yields the real list
/// rather than an empty grid. Do NOT shrink these timeouts — that
/// reintroduces the silent-empty-on-cold-HDD failure the v3.6.3 work
/// exists to kill. This handler intentionally MIRRORS rather than
/// refactors `do_play`'s block: `do_play` is just-stabilised and its
/// CLAUDE.md Hard-Won-Lessons entry says do NOT touch it.
///
/// `origin_status` is `"offline"` iff remote origins ARE configured but
/// none returned a list (distinct from an empty-but-healthy library, so
/// the SPA can show "library offline" ≠ "empty" — AC-3.4). Posters are
/// best-effort TMDB-enriched here (web-remote T-4): one `/search/movie`
/// per UNIQUE title, bounded concurrency, fail-soft to `None` (SPA then
/// renders a titled fallback tile per AC-3.2). De-duped by (lowercased
/// title, year) with local precedence (mirrors do_play's
/// local-before-remote ordering).
async fn handle_library(State(state): State<SharedState>) -> Json<Value> {
    use std::collections::HashSet;

    // v3.6.3 cold-origin pattern — see do_play ~L910. Do NOT shrink.
    const PING_TIMEOUT_SECS: u64 = 2;
    const LIST_TIMEOUT_SECS: u64 = 25;

    let mut library: Vec<crate::library_origin::LibraryEntry> = Vec::new();
    // De-dupe by (lowercased title, year); first writer wins, and local
    // is enumerated first → local precedence (mirrors do_play's
    // local-before-remote ordering).
    let mut seen: HashSet<(String, Option<u32>)> = HashSet::new();

    // (1) Local curated dirs. The walk can be heavy on a cold disk —
    //     run it off the async runtime.
    let local_roots = state.config.library_dirs();
    if !local_roots.is_empty() {
        if let Ok(local) = tokio::task::spawn_blocking(move || {
            crate::library_origin::enumerate_library(&local_roots)
        })
        .await
        {
            for e in local {
                if seen.insert((e.title.to_lowercase(), e.year)) {
                    library.push(e);
                }
            }
        }
    }

    // (2) Remote serve-library origins (the library collection lives here).
    let mut any_origin_listed = false;
    for origin in &state.config.remote_origins {
        let base = origin.trim_end_matches('/');
        let client = reqwest::Client::new();

        // Liveness ping — no library-FS access on the origin side.
        let alive = matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(PING_TIMEOUT_SECS),
                client
                    .get(format!("{}/library/stream", base))
                    .query(&[("h", "__spela_liveness__")])
                    .send(),
            )
            .await,
            Ok(Ok(_))
        );
        if !alive {
            tracing::warn!(
                "/library: remote origin {} unreachable (liveness ping failed) — skipping",
                base
            );
            continue;
        }

        // Origin up — generous window for a cold library drive.
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(LIST_TIMEOUT_SECS),
            client.get(format!("{}/library/list", base)).send(),
        )
        .await;
        match resp {
            Ok(Ok(r)) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => {
                    if let Some(arr) = v.get("entries").and_then(|e| e.as_array()) {
                        any_origin_listed = true;
                        for item in arr {
                            if let Ok(entry) = serde_json::from_value::<
                                crate::library_origin::LibraryEntry,
                            >(item.clone())
                            {
                                if seen.insert((entry.title.to_lowercase(), entry.year)) {
                                    library.push(entry);
                                }
                            }
                        }
                        tracing::info!("/library: origin {} listed {} entries", base, arr.len());
                    }
                }
                Err(e) => tracing::warn!("/library: origin {} /library/list bad JSON: {}", base, e),
            },
            Ok(Ok(r)) => tracing::warn!(
                "/library: origin {} /library/list -> HTTP {}",
                base,
                r.status()
            ),
            Ok(Err(e)) => {
                tracing::warn!("/library: origin {} /library/list failed: {}", base, e)
            }
            Err(_) => tracing::warn!(
                "/library: origin {} /library/list timed out ({}s) despite liveness OK",
                base,
                LIST_TIMEOUT_SECS
            ),
        }
    }

    // "offline" ONLY when origins are configured yet none produced a
    // list — a healthy-but-empty library must read as "ok"/empty so the
    // SPA distinguishes "offline" from "empty" (AC-3.4).
    let origin_status = if !state.config.remote_origins.is_empty() && !any_origin_listed {
        "offline"
    } else {
        "ok"
    };

    // Web-remote T-4: best-effort TMDB poster enrichment. Entries arrive
    // `poster_url: None` (serve-library is keyless; local enumerate sets
    // None). One lookup per UNIQUE (lowercased title, year) — keyed with
    // the year so same-title remakes don't share a poster — via a
    // per-scan dedupe cache + bounded concurrency (tokio JoinSet, no
    // extra dep) so a 50+ film library doesn't serialise into a
    // multi-second wall. `movie_poster` itself is snappy (year-precise
    // first call; /search/multi fallback only on a miss). Fully
    // fail-soft: any miss leaves `None` → SPA titled fallback (AC-3.2).
    // No-ops when TMDB key unset (movie_poster guards).
    if !library.is_empty() {
        let engine = std::sync::Arc::new(crate::search::SearchEngine::new(
            state.config.tmdb_api_key.clone(),
            state.config.mdblist_api_key.clone(),
        ));
        let mut want: Vec<(String, Option<u32>)> = library
            .iter()
            .filter(|e| e.poster_url.is_none())
            .map(|e| (e.title.to_lowercase(), e.year))
            .collect();
        want.sort();
        want.dedup();
        let mut posters: std::collections::HashMap<(String, Option<u32>), String> =
            std::collections::HashMap::new();
        for chunk in want.chunks(8) {
            let mut set = tokio::task::JoinSet::new();
            for key in chunk {
                let engine = engine.clone();
                let key = key.clone();
                set.spawn(async move {
                    let p = engine.movie_poster(&key.0, key.1).await;
                    (key, p)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((key, Some(url))) = joined {
                    posters.insert(key, url);
                }
            }
        }
        for e in library.iter_mut() {
            if e.poster_url.is_none() {
                if let Some(url) = posters.get(&(e.title.to_lowercase(), e.year)) {
                    e.poster_url = Some(url.clone());
                }
            }
        }
    }

    Json(json!({ "library": library, "origin_status": origin_status }))
}

// ----- Apr 29, 2026: queue endpoints -----
//
// Queue lets the user line up the next item to play after natural EOF.
// `cast_health_monitor` pops the front entry when the current stream
// reaches HWM_CLEAR_FRACTION and fires a self-call to /play. FIFO.
//
// CLI: `spela queue add <result_id> [--cast <name>]` resolves a search
// result into a QueuedItem and POSTs here. `spela queue list` GETs.
// `spela queue clear` DELETEs. CLI is implemented in main.rs.

async fn handle_queue_list(State(state): State<SharedState>) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    Json(json!({"queue": app_state.queue}))
}

/// Apr 29, 2026: queue-add request payload. The CLI sends `result_id` for
/// the common path (resolved server-side from last_search.json); explicit
/// fields below let API consumers bypass last_search lookup if they have
/// a magnet directly. result_id wins if both are provided.
#[derive(serde::Deserialize)]
pub struct QueueAddRequest {
    pub result_id: Option<usize>,
    pub cast_name: Option<String>,
    pub smooth: Option<bool>,
    // Direct-payload fields — used when result_id is None.
    pub magnet: Option<String>,
    pub title: Option<String>,
    pub show: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub imdb_id: Option<String>,
    pub file_index: Option<u32>,
    pub poster_url: Option<String>,
    pub quality: Option<String>,
    pub size: Option<String>,
}

async fn handle_queue_add(
    State(state): State<SharedState>,
    Json(req): Json<QueueAddRequest>,
) -> Json<Value> {
    // Resolve result_id (if provided) against the server's last_search.json.
    // This is the same lookup path `do_play` uses — keeping it server-side
    // means CLI clients don't need to share the server's filesystem.
    let item = if let Some(rid) = req.result_id {
        match AppState::load_last_search(&state.state_dir) {
            Some(search) => {
                let result = match search.results.iter().find(|r| r.id == rid) {
                    Some(r) => r,
                    None => {
                        return Json(json!({
                            "error": format!("Result #{} not found in last search", rid)
                        }))
                    }
                };
                let title = bypass_match_title(
                    search.show.as_ref().map(|s| s.title.as_str()),
                    search.searching.as_ref().map(|e| (e.season, e.episode)),
                    &result.title,
                );
                crate::state::QueuedItem {
                    magnet: result.magnet.clone(),
                    title,
                    show: search.show.as_ref().map(|s| s.title.clone()),
                    season: search.searching.as_ref().map(|e| e.season),
                    episode: search.searching.as_ref().map(|e| e.episode),
                    imdb_id: search.show.as_ref().and_then(|s| s.imdb_id.clone()),
                    file_index: result.file_index,
                    cast_name: req.cast_name.clone(),
                    target: None,
                    poster_url: search.show.as_ref().and_then(|s| s.poster_url.clone()),
                    quality: Some(result.quality.clone()),
                    size: Some(result.size.clone()),
                    smooth: req.smooth.unwrap_or(false),
                }
            }
            None => {
                return Json(json!({
                    "error": "No previous search results — run `spela search` first."
                }))
            }
        }
    } else if let Some(magnet) = req.magnet {
        // Apr 30, 2026 SSRF defense — see torrent_engine::validate_magnet_uri.
        if let Err(e) = torrent_engine::validate_magnet_uri(&magnet) {
            return Json(json!({"error": format!("Invalid magnet: {}", e)}));
        }
        // Direct payload — caller fully populated.
        crate::state::QueuedItem {
            magnet,
            title: req.title.unwrap_or_else(|| "Unknown".into()),
            show: req.show,
            season: req.season,
            episode: req.episode,
            imdb_id: req.imdb_id,
            file_index: req.file_index,
            cast_name: req.cast_name,
            target: None,
            poster_url: req.poster_url,
            quality: req.quality,
            size: req.size,
            smooth: req.smooth.unwrap_or(false),
        }
    } else {
        return Json(json!({
            "error": "Need either `result_id` or `magnet` to queue an item."
        }));
    };

    let mut app_state = AppState::load(&state.state_dir);
    app_state.queue.push(item.clone());
    if let Err(e) = app_state.save(&state.state_dir) {
        return Json(json!({"error": format!("save failed: {e}")}));
    }
    Json(json!({
        "status": "queued",
        "queue_length": app_state.queue.len(),
        "added": item,
    }))
}

async fn handle_queue_clear(State(state): State<SharedState>) -> Json<Value> {
    let mut app_state = AppState::load(&state.state_dir);
    let cleared = app_state.queue.len();
    app_state.queue.clear();
    if let Err(e) = app_state.save(&state.state_dir) {
        return Json(json!({"error": format!("save failed: {e}")}));
    }
    Json(json!({"status": "cleared", "removed": cleared}))
}

async fn handle_get_config(State(state): State<SharedState>) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    Json(json!({"preferences": app_state.preferences}))
}

async fn handle_set_config(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    // Apr 30, 2026 (M3): cap each preference field to a reasonable length.
    // Pre-fix, an attacker (per-LAN, per-Host-allowlist) could flood
    // state.json by setting multi-megabyte preference strings — small
    // amplification but persistent across restarts.
    const MAX_PREF_LEN: usize = 256;
    let mut app_state = AppState::load(&state.state_dir);
    if let Some(obj) = body.as_object() {
        if let Some(v) = obj.get("default_target").and_then(|v| v.as_str()) {
            if v.len() <= MAX_PREF_LEN {
                app_state.preferences.default_target = v.into();
            }
        }
        if let Some(v) = obj.get("chromecast_name").and_then(|v| v.as_str()) {
            if v.len() <= MAX_PREF_LEN {
                app_state.preferences.chromecast_name = Some(v.into());
            }
        }
        if let Some(v) = obj.get("preferred_quality").and_then(|v| v.as_str()) {
            if v.len() <= MAX_PREF_LEN {
                app_state.preferences.preferred_quality = v.into();
            }
        }
    }
    let _ = app_state.save(&state.state_dir);
    Json(json!({"preferences": app_state.preferences}))
}

async fn handle_cast_info(
    State(state): State<SharedState>,
    Json(req): Json<CastInfoRequest>,
) -> Json<Value> {
    let device = req.device.unwrap_or_else(|| get_current_device(&state));
    // Apr 30, 2026 (M4): cap device-name length before flowing into mDNS
    // resolution. mdns-sd is reasonably hardened but unauthenticated weird
    // input flowing into mDNS lookups is unnecessary surface.
    if device.len() > 256 {
        return Json(json!({"error": "device name too long (max 256 chars)"}));
    }
    let state_clone = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&state_clone.cast);
        cast.get_info(&device)
    })
    .await;
    match result {
        Ok(Ok(info)) => Json(serde_json::to_value(info).unwrap_or(json!({"error": "serialize"}))),
        Ok(Err(e)) => Json(json!({"error": e.to_string()})),
        Err(e) => Json(json!({"error": e.to_string()})),
    }
}

/// Stream the transcoded file with chunked transfer encoding (no Content-Length).
/// Tails the growing file as ffmpeg writes to it. No stall timeout — ffmpeg dying
/// is the only termination signal, supporting indefinite pauses.
///
/// Range request support (for reconnection):
/// - Honors `Range: bytes=N-` by seeking to offset N before streaming
/// - NEVER advertises `Accept-Ranges` or sends 206 — Chromecast interprets those
///   as "this is a seekable VOD file", which conflicts with StreamType::Live and
///   causes it to probe for Content-Length, fail, and go idle
/// - Always responds 200 with chunked transfer, even for Range requests
/// - This allows non-Chromecast clients to reconnect at an offset while keeping
///   Chromecast in live streaming mode
async fn handle_transcode_stream(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    let media_dir = std::fs::canonicalize(&media_dir).unwrap_or(media_dir);
    let path = media_dir.join("transcoded_aac.mp4");
    let ffmpeg_pid = *lock_recover(&state.ffmpeg_pid);

    let start_offset = parse_range_start(headers.get("range").and_then(|v| v.to_str().ok()));

    if start_offset > 0 {
        tracing::info!(
            "Transcode stream: Range request, seeking to byte {}",
            start_offset
        );
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);

    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        // Wait for file to exist (ffmpeg may not have written it yet)
        for _ in 0..30 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        }

        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("Failed to open transcoded file: {}", e);
                return;
            }
        };

        // Seek to requested offset for reconnection
        if start_offset > 0 {
            // Verify the file has enough data to seek to
            if let Ok(metadata) = tokio::fs::metadata(&path).await {
                if start_offset <= metadata.len() {
                    if let Err(e) = file.seek(std::io::SeekFrom::Start(start_offset)).await {
                        tracing::warn!("Transcode stream: seek to {} failed: {}", start_offset, e);
                        // Fall through — stream from beginning
                    }
                } else {
                    tracing::warn!(
                        "Transcode stream: requested offset {} beyond file size {}, streaming from start",
                        start_offset, metadata.len()
                    );
                }
            }
        }

        let mut buf = vec![0u8; 64 * 1024]; // 64KB read buffer

        loop {
            match file.read(&mut buf).await {
                Ok(0) => {
                    // At EOF — check if ffmpeg is still running
                    let ffmpeg_alive = ffmpeg_pid
                        .map(|pid| unsafe { crate::torrent::kill_check(pid) })
                        .unwrap_or(false);

                    if !ffmpeg_alive {
                        // ffmpeg is done, send any remaining data and close
                        break;
                    }

                    // ffmpeg still running — file will grow, wait and retry.
                    // No stall timeout: supports indefinite pauses.
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                }
                Ok(n) => {
                    let chunk = bytes::Bytes::copy_from_slice(&buf[..n]);
                    if tx.send(Ok(chunk)).await.is_err() {
                        // Client disconnected
                        tracing::info!("Transcode stream client disconnected");
                        break;
                    }
                }
                Err(e) => {
                    tracing::error!("Transcode stream read error: {}", e);
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(stream);

    // CRITICAL: Never send Accept-Ranges or 206 status — Chromecast Default Media
    // Receiver interprets those as "seekable VOD content", overriding StreamType::Live.
    // It then probes for Content-Length, fails (growing file), and abandons playback.
    // Always respond 200 with chunked transfer to keep Chromecast in live mode.
    axum::response::Response::builder()
        .header("Content-Type", "video/mp4")
        .header("Cache-Control", "no-cache, no-store")
        .header("Connection", "keep-alive")
        .body(body)
        .unwrap()
}

// --- Custom Cast Receiver Endpoints ---

/// Serve the custom receiver HTML.
async fn handle_cast_receiver_html() -> impl IntoResponse {
    const RECEIVER_HTML: &str = include_str!("../static/cast-receiver.html");
    axum::response::Response::builder()
        .header("Content-Type", "text/html; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(axum::body::Body::from(RECEIVER_HTML))
        .unwrap()
}

/// Serve the web-remote SPA (web-remote spec US-1..US-5). Same
/// `include_str!`'d single-asset, no-build pattern as
/// `handle_cast_receiver_html` — one artifact compiled into the binary,
/// served same-origin from `/remote` so there is zero CORS/Host friction.
/// T-1 ships a dark stub; the full hash-routed SPA shell is Phase 3+.
async fn handle_remote_html() -> impl IntoResponse {
    // 2026-08-04: PREFER the on-disk SPA so a frontend change goes live on the
    // next page-load with NO rebuild+restart (a restart would drop live streams).
    // Falls back to the compile-time embedded copy if the file is missing, so the
    // binary stays standalone-capable. `CARGO_MANIFEST_DIR` is the repo root on
    // the build host (spela is built + run on the same host), giving an absolute
    // path independent of the systemd WorkingDirectory. A per-request read of a
    // ~120 KB file is trivial (OS page cache) for a single-user LAN app.
    const REMOTE_HTML_EMBEDDED: &str = include_str!("../static/remote.html");
    const REMOTE_HTML_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/static/remote.html");
    let body = tokio::fs::read_to_string(REMOTE_HTML_PATH)
        .await
        .unwrap_or_else(|_| REMOTE_HTML_EMBEDDED.to_string());
    axum::response::Response::builder()
        .header("Content-Type", "text/html; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(axum::body::Body::from(body))
        .unwrap()
}

/// Bare `/` → the web remote, so `http://spela.home` (no path, no port)
/// lands on the SPA. 307 (temporary) keeps `/` free for any future use
/// and avoids browsers caching it as permanent.
async fn handle_root_redirect() -> impl IntoResponse {
    axum::response::Redirect::temporary("/remote")
}

/// Serve the intro clip from config dir.
async fn handle_cast_receiver_intro() -> impl IntoResponse {
    let path = crate::transcode::find_intro();
    match path {
        Some(p) => match tokio::fs::read(&p).await {
            Ok(data) => axum::response::Response::builder()
                .header("Content-Type", "video/mp4")
                .header("Content-Length", data.len().to_string())
                .body(axum::body::Body::from(data))
                .unwrap(),
            Err(_) => axum::response::Response::builder()
                .status(404)
                .body(axum::body::Body::from("Intro not found"))
                .unwrap(),
        },
        None => axum::response::Response::builder()
            .status(404)
            .body(axum::body::Body::from("No intro configured"))
            .unwrap(),
    }
}

// --- HLS Streaming Endpoints (Apr 15, 2026 rework) ---
//
// The original `/stream/transcode` endpoint serves a growing fragmented MP4
// with chunked transfer encoding and always returns HTTP 200 (never 206).
// Chromecast Default Media Receiver's MP4 parser refuses that combination
// and silently drops to player_state=IDLE — the "blue cast icon" failure
// mode `cast_health_monitor` exists to detect. The HLS endpoints below
// replace that path with a proper segment-based streaming format that the
// receiver supports natively (Shaka Player handles HLS out of the box).
//
// Layout under <media_dir>/transcoded_hls/:
//   - playlist.m3u8 (event-type, appendable, ENDLIST written when ffmpeg closes)
//   - init.mp4      (fmp4 init segment with moov box)
//   - seg_NNNNN.m4s (6-second fmp4 segments)
//
// All three handlers go through `serve_static_with_range`, which honors HTTP
// Range requests with proper 206 / Content-Range / Accept-Ranges headers and
// always sets a real Content-Length. That's exactly what Default Media
// Receiver wants — and exactly what `/stream/transcode` doesn't provide.

/// Resolve the spela media dir to an absolute, canonicalized path. Mirrors
/// the inline logic the cast-receiver handlers had been duplicating.
fn resolve_media_dir(state: &SharedState) -> PathBuf {
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    std::fs::canonicalize(&media_dir).unwrap_or(media_dir)
}

/// Parse an HTTP `Range: bytes=N-M` header into `(start, end)` inclusive
/// byte offsets, clamped to the file's actual size. Falls back to
/// `(0, total_size - 1)` for missing or malformed headers.
fn parse_http_range_header(header: Option<&str>, total_size: u64) -> (u64, u64) {
    if total_size == 0 {
        return (0, 0);
    }
    let last_byte = total_size - 1;
    let header = match header {
        Some(h) => h,
        None => return (0, last_byte),
    };
    let rest = match header.strip_prefix("bytes=") {
        Some(r) => r,
        None => return (0, last_byte),
    };
    // Take the FIRST range only (multipart range responses are not implemented).
    let first_range = rest.split(',').next().unwrap_or("").trim();
    let parts: Vec<&str> = first_range.splitn(2, '-').collect();
    if parts.len() != 2 {
        return (0, last_byte);
    }
    let start = parts[0].trim().parse::<u64>().unwrap_or(0);
    let end = if parts[1].trim().is_empty() {
        last_byte
    } else {
        parts[1].trim().parse::<u64>().unwrap_or(last_byte)
    };
    (start.min(last_byte), end.min(last_byte))
}

/// Serve a static file with proper HTTP Range support.
///
/// This is the helper the HLS endpoints + the new cast-friendly Range-aware
/// path use. It always sets `Content-Length`, always honors `Range:` requests
/// with `206 Partial Content` + `Content-Range`, and always advertises
/// `Accept-Ranges: bytes`. That's what Chromecast Default Media Receiver +
/// Shaka Player + every browser media element expects.
///
/// Streaming is via a tokio mpsc channel + `Body::from_stream` so we don't
/// have to load the whole file into memory. 64 KB read chunks balance CPU /
/// syscall overhead against memory.
async fn serve_static_with_range(
    path: PathBuf,
    content_type: &'static str,
    headers: &HeaderMap,
) -> axum::response::Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let metadata = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => {
            return axum::response::Response::builder()
                .status(404)
                .header("Content-Type", "text/plain")
                .body(axum::body::Body::from("Not found"))
                .unwrap();
        }
    };
    let total_size = metadata.len();

    let range_header = headers.get("range").and_then(|v| v.to_str().ok());
    let (start, end) = parse_http_range_header(range_header, total_size);
    let bytes_to_send = end.saturating_sub(start).saturating_add(1);
    let is_partial = range_header.is_some();

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("serve_static_with_range: open failed for {:?}: {}", path, e);
            return axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("Read error"))
                .unwrap();
        }
    };

    if start > 0 {
        if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
            tracing::error!(
                "serve_static_with_range: seek to {} failed for {:?}: {}",
                start,
                path,
                e
            );
            return axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("Seek error"))
                .unwrap();
        }
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);
    let mut remaining = bytes_to_send;

    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let to_read = std::cmp::min(remaining as usize, buf.len());
            match file.read(&mut buf[..to_read]).await {
                Ok(0) => break,
                Ok(n) => {
                    let n_u64 = n as u64;
                    let chunk = bytes::Bytes::copy_from_slice(&buf[..n]);
                    remaining = remaining.saturating_sub(n_u64);
                    if tx.send(Ok(chunk)).await.is_err() {
                        // Client disconnected — Chromecast often does this
                        // between segment requests on a keep-alive connection.
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(stream);

    let mut builder = axum::response::Response::builder()
        .header("Content-Type", content_type)
        .header("Content-Length", bytes_to_send.to_string())
        .header("Accept-Ranges", "bytes")
        .header("Cache-Control", "no-cache");

    if is_partial {
        builder = builder.status(206).header(
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, total_size),
        );
    } else {
        builder = builder.status(200);
    }

    builder.body(body).unwrap()
}

/// Serve the HLS media playlist (the one ffmpeg writes — segment list with
/// EXTINF + ENDLIST). Older Chromecasts won't accept this directly as the
/// cast LOAD URL because it lacks CODECS / RESOLUTION / BANDWIDTH metadata
/// — they need the master playlist (`/hls/master.m3u8`) instead.
/// Apr 29, 2026: Parse ffmpeg's playlist.m3u8 into the structural pieces we
/// need to PAD into a full-duration VOD manifest.
///
/// Returns:
///   - `header_lines`: every line up to but not including the first `#EXTINF:`
///     entry (preserves `#EXTM3U`, `#EXT-X-VERSION`, `#EXT-X-TARGETDURATION`,
///     `#EXT-X-MEDIA-SEQUENCE`, etc.). These are echoed verbatim into the
///     padded output.
///   - `entries`: each emitted segment's (extinf_secs, filename) pair.
///   - `had_endlist`: whether ffmpeg already appended `#EXT-X-ENDLIST` (it
///     does so on clean shutdown). If true, the manifest is already complete
///     and padding is a no-op.
///
/// Pure function. No I/O. Trivially testable.
pub fn parse_hls_playlist_for_padding(body: &str) -> (Vec<String>, Vec<(f64, String)>, bool) {
    let mut header_lines = Vec::new();
    let mut entries: Vec<(f64, String)> = Vec::new();
    let mut had_endlist = false;
    let mut pending_extinf: Option<f64> = None;
    let mut header_done = false;

    for line in body.lines() {
        let line = line.trim_end();
        if line == "#EXT-X-ENDLIST" {
            had_endlist = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            // Format: `#EXTINF:10.427089,` (sometimes with title after comma)
            header_done = true;
            let secs_str = rest.split(',').next().unwrap_or("0");
            pending_extinf = secs_str.parse::<f64>().ok();
            continue;
        }
        // A non-comment line after a pending EXTINF is the segment filename.
        if pending_extinf.is_some() && !line.is_empty() && !line.starts_with('#') {
            if let Some(secs) = pending_extinf.take() {
                entries.push((secs, line.to_string()));
            }
            continue;
        }
        // Anything else before the first EXTINF is header.
        if !header_done {
            header_lines.push(line.to_string());
        }
    }
    (header_lines, entries, had_endlist)
}

/// Apr 29, 2026: Generate a VOD-style padded manifest from ffmpeg's actual
/// playlist + the source's known total duration.
///
/// Strategy:
///   1. Compute remaining content duration: `duration - ss_offset` (clamped
///      to ≥ 0). This is the wall-clock playback time the receiver should
///      see in its progress bar. ss_offset accounts for `--seek N` or
///      auto-resume (ffmpeg's HLS output starts at t=0 regardless of
///      source seek; only `duration - ss_offset` of content is in the
///      transcoded stream).
///   2. Compute average EXTINF from emitted segments. Falls back to the
///      `default_segment_secs` (`hls_time` arg, typically 6) when no
///      segments emitted yet.
///   3. Predict total segments: `ceil(remaining / avg) + 2-buffer`. The
///      +2 covers keyframe-alignment variance — actual segment count
///      typically lands within ±1 of `remaining/avg`.
///   4. Output: header verbatim → emitted entries verbatim → padded
///      placeholder entries (using avg as EXTINF) → `#EXT-X-ENDLIST`.
///
/// If the receiver's accumulated playback (sum of EXTINF as it advances)
/// reaches a placeholder segment that ffmpeg never produces, the long-poll
/// in `handle_hls_segment` waits up to 28 s then 503s. Receiver retries
/// or gracefully ends.
///
/// Pure function. No I/O. Inputs/outputs match what tests can construct.
pub fn build_padded_vod_manifest(
    body: &str,
    remaining_duration_secs: f64,
    default_segment_secs: f64,
) -> String {
    let (header_lines, entries, had_endlist) = parse_hls_playlist_for_padding(body);

    // If ffmpeg already finished + ENDLIST is present, use the manifest as-is.
    if had_endlist {
        return body.to_string();
    }

    // Compute average EXTINF from emitted segments, defaulting if none.
    let avg_extinf = if entries.is_empty() {
        default_segment_secs.max(1.0)
    } else {
        let sum: f64 = entries.iter().map(|(s, _)| *s).sum();
        (sum / entries.len() as f64).max(1.0)
    };

    let remaining = remaining_duration_secs.max(0.0);
    let predicted_total = ((remaining / avg_extinf).ceil() as usize) + 2;

    // We never want to produce FEWER entries than ffmpeg has actually
    // written — that would point the receiver at non-existent indexes and
    // truncate playback observably. If the sum-of-existing-extinf already
    // exceeds the predicted total span, take whichever is larger.
    let predicted_total = predicted_total.max(entries.len() + 1);

    let mut out = String::new();
    for line in &header_lines {
        out.push_str(line);
        out.push('\n');
    }
    // Emit existing entries with their REAL EXTINF — receiver's progress bar
    // should reflect actual segment durations for what's already on disk.
    for (extinf, name) in &entries {
        out.push_str(&format!("#EXTINF:{:.6},\n", extinf));
        out.push_str(name);
        out.push('\n');
    }
    // Pad with placeholder segments using the predicted EXTINF.
    //
    // The extension is DERIVED, never assumed. The NVENC path writes `seg_NNNNN.ts`;
    // the browser HEVC pass-through writes `seg_NNNNN.m4s`. Hardcoding `.ts` here is
    // what forced `handle_hls_playlist` to skip padding entirely for fMP4 (padding
    // would have pointed at `.ts` files that never exist) — and that skip is what
    // served iOS a bare LIVE playlist, so its native player started at the live edge
    // and stalled forever. See the caller for the full reasoning. Prefer the real
    // emitted entries; fall back to the `#EXT-X-MAP` header, which marks fMP4 even
    // when ffmpeg has not written a single segment yet.
    let seg_ext = entries
        .last()
        .and_then(|(_, name)| name.rsplit_once('.').map(|(_, ext)| ext.to_string()))
        .unwrap_or_else(|| {
            if header_lines.iter().any(|l| l.starts_with("#EXT-X-MAP")) {
                "m4s".to_string()
            } else {
                "ts".to_string()
            }
        });
    for i in entries.len()..predicted_total {
        out.push_str(&format!("#EXTINF:{:.6},\n", avg_extinf));
        out.push_str(&format!("seg_{:05}.{}\n", i, seg_ext));
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

async fn handle_hls_playlist(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("?");
    let range = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    tracing::info!("HLS playlist hit: ua={:?} range={:?}", ua, range);
    let path = resolve_media_dir(&state)
        .join("transcoded_hls")
        .join("playlist.m3u8");

    // Apr 29, 2026: VOD-padded manifest mode (config.vod_manifest_padded).
    // Predicted full-duration manifest with ENDLIST upfront — receiver
    // treats the stream as VOD with honest total duration, so current_time
    // doesn't inflate and HWM saves stay accurate.  Companion:
    // handle_hls_segment's long-poll for not-yet-written placeholders.
    // Trade-off: enables receiver-side total-duration display at the cost
    // of DMR rendering a persistent progress-bar overlay.  Default off;
    // live mode (this path skipped) = no overlay AND no total display.
    // See spela CLAUDE.md § "DMR overlay is stream-type-dependent".
    // 2026-08-31: fMP4 is padded like everything else. It used to be SKIPPED —
    // "VOD-padding appends `.ts` placeholders, which would 404 against `.m4s`
    // segments" — true of the old hardcoded extension, but the skip was a far
    // worse bug than the one it dodged, and `build_padded_vod_manifest` now
    // derives the extension instead.
    //
    // What the skip cost: an unpadded playlist carries no ENDLIST and no
    // PLAYLIST-TYPE, which per the HLS spec means LIVE — so a player starts
    // near the LIVE EDGE, i.e. the segment ffmpeg is writing right now. That was
    // survivable only because the SPA's hls.js is configured `startPosition:0`.
    // iOS never runs hls.js: `canPlayType("application/vnd.apple.mpegurl")` is
    // truthy there, so the native AVPlayer takes the stream, honours LIVE
    // semantics, labels it "Live Broadcast" and starts at the edge. Reproduced
    // 2026-08-31 on iPhone: Star City (x265 → pass-through) fetched segments
    // 21-27, stalled, and then re-polled the playlist forever without ever
    // requesting another segment — endless "Buffering…". The Diplomat (H.264 →
    // NVENC → `.ts` → padded) played fine on the same phone, minutes apart.
    //
    // Padding gives every browser path one shape: starts at 0, honest total
    // duration, real scrubbing. Do NOT reintroduce an fMP4 exemption here; if a
    // future muxer emits some third extension, teach the padder that extension.
    if state.config.vod_manifest_padded {
        match tokio::fs::read_to_string(&path).await {
            Ok(body) => {
                let app_state = AppState::load(&state.state_dir);
                let (mut duration, ss_offset) = app_state
                    .current
                    .as_ref()
                    .map(|c| (c.duration.unwrap_or(0.0), c.ss_offset))
                    .unwrap_or((0.0, 0.0));
                // 2026-07-01: fallback to the per-transcode `.source_duration`
                // sidecar (written by do_play) when CurrentStream.duration is
                // missing — otherwise an unknown duration falls through to the
                // bare-live serve and reintroduces the 15s live-edge stall.
                if duration <= 0.0 {
                    if let Ok(s) = std::fs::read_to_string(
                        resolve_media_dir(&state)
                            .join("transcoded_hls")
                            .join(".source_duration"),
                    ) {
                        if let Ok(d) = s.trim().parse::<f64>() {
                            duration = d;
                        }
                    }
                }
                let remaining = (duration - ss_offset).max(0.0);
                if remaining > 0.0 {
                    let padded = build_padded_vod_manifest(&body, remaining, 6.0);
                    tracing::debug!(
                        "HLS playlist: padded VOD manifest ({} bytes, remaining={:.0}s)",
                        padded.len(),
                        remaining
                    );
                    return axum::response::Response::builder()
                        .status(200)
                        .header("Content-Type", "application/vnd.apple.mpegurl")
                        .header("Content-Length", padded.len().to_string())
                        .header("Cache-Control", "no-cache")
                        .body(axum::body::Body::from(padded))
                        .unwrap();
                } else {
                    tracing::warn!(
                        "HLS playlist: vod_manifest_padded enabled but duration unknown — falling through to default serve"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    "HLS playlist read failed: {}; falling back to file serve",
                    e
                );
            }
        }
    }

    // Apr 28, 2026 [EXPERIMENTAL — superseded by vod_manifest_padded above]:
    // Plain ENDLIST append. Side effects (chase-the-end / HWM inflation)
    // documented in spela TODO.md. Kept gated behind its own flag for
    // research/comparison purposes.
    if state.config.experimental_endlist_hack {
        match tokio::fs::read_to_string(&path).await {
            Ok(body) => {
                let body = if body.contains("#EXT-X-ENDLIST") {
                    body
                } else {
                    let mut b = body;
                    if !b.ends_with('\n') {
                        b.push('\n');
                    }
                    b.push_str("#EXT-X-ENDLIST\n");
                    tracing::debug!("HLS playlist: appended ENDLIST hack");
                    b
                };
                return axum::response::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/vnd.apple.mpegurl")
                    .header("Content-Length", body.len().to_string())
                    .header("Cache-Control", "no-cache")
                    .body(axum::body::Body::from(body))
                    .unwrap();
            }
            Err(e) => {
                tracing::warn!(
                    "HLS playlist read failed: {}; falling back to file serve",
                    e
                );
                // fall through
            }
        }
    }

    serve_static_with_range(path, "application/vnd.apple.mpegurl", &headers).await
}

/// Serve a synthetic HLS master playlist that declares CODECS / RESOLUTION /
/// BANDWIDTH and points at the media playlist (`playlist.m3u8`) ffmpeg
/// generates. CrKey 1.56 firmware on 1st-gen Chromecasts won't load a media
/// playlist directly via LOAD — Apr 15, 2026 live test against Bedroom TV
/// proved the receiver fetches the bare media playlist 4 times in a row
/// then bails to player_state=IDLE / idle_reason=ERROR without ever
/// requesting a single segment, while Apple's bipbop reference HLS stream
/// (which has a proper master playlist) plays in 5 seconds on the SAME
/// device. The diagnostic difference: bipbop's master playlist declares
/// CODECS="avc1.64001f,mp4a.40.2" + BANDWIDTH + RESOLUTION; ffmpeg's
/// generated media playlist declares none of that. Without those hints
/// the older Shaka Player can't pre-validate the stream and gives up.
///
/// We generate the master playlist on the fly here rather than wiring up a
/// second ffmpeg pass, because the CODECS string is constant for every
/// spela transcode (h264_nvenc preset p4 outputs H.264 High@4.0 →
/// `avc1.640028`, AAC LC stereo → `mp4a.40.2`) and BANDWIDTH /
/// RESOLUTION are also fixed by spela's standard 1920×1080 / ~6 Mbps
/// transcode profile.
/// Rewrite an HLS master playlist's `CODECS="..."` so HEVC codec strings are
/// browser-accepted. ffmpeg emits e.g. `hvc1.2.4.L150.B01`; Chrome's MSE rejects
/// that constraint-flags tail (`isTypeSupported` → false) but accepts the same
/// string without it (`hvc1.2.4.L150`). We strip a trailing `.B..`-style
/// component from any hvc1/hev1 codec token. Non-HEVC codecs (avc1, mp4a) and
/// every other line pass through unchanged.
fn normalize_hls_master_codecs(master: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in master.lines() {
        if let Some(cstart) = line.find("CODECS=\"") {
            let head = &line[..cstart + 8];
            let rest = &line[cstart + 8..];
            if let Some(qend) = rest.find('"') {
                let codecs = &rest[..qend];
                let tail = &rest[qend..];
                let fixed = codecs
                    .split(',')
                    .map(|c| {
                        let c = c.trim();
                        if c.starts_with("hvc1.") || c.starts_with("hev1.") {
                            let parts: Vec<&str> = c.split('.').collect();
                            // hvc1 . profile . compat . Lxxx . <constraint-flags>
                            if parts.len() >= 5 && parts[4].starts_with('B') {
                                return parts[..4].join(".");
                            }
                        }
                        c.to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                out.push(format!("{}{}{}", head, fixed, tail));
                continue;
            }
        }
        out.push(line.to_string());
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// Resolve a search-result id to a COMPLETE on-disk source file (Local Bypass /
/// library match) for DIRECT VLC streaming — no transcode, no HLS. Returns the
/// path + a human display name. None if the source isn't downloaded yet.
/// (2026-07-13: "Open in VLC" feature — VLC decodes HEVC/DV/anything natively
/// with full seek, sidestepping the browser HLS pipeline entirely.)
/// How small an on-disk file may be, relative to the release the ranker chose,
/// and still stand in for it. Below this it is a quality DOWNGRADE rather than
/// a different copy of the same thing, and Bypass declines it.
///
/// 0.75 is picked to keep both cases on the record. A remux a few hundred MB
/// smaller than the ranked one (Apr 15: ~0.93) is the same encode class and must
/// still bypass — forcing a fresh download for that was a real bug. A 1.00 GB
/// x265 standing in for a 5.09 GB WEB-DL (0.19) is not the same thing at all.
const MIN_BYPASS_SIZE_FRACTION: f64 = 0.75;

/// Whether an on-disk file is close enough in size to the chosen release to
/// stand in for it. One-sided on purpose: BIGGER is always fine — it is the same
/// content at equal or better quality, or simply a different container — and only
/// materially smaller is refused. `have == 0` means the size could not be read,
/// which is not evidence of a downgrade, so it passes and the other health checks
/// decide.
/// 2026-11-07: the ranker's judgement applied to a copy Local Bypass found on disk
/// (`search::on_disk_copy_worse_on`): the parts on which it is worse than the chosen
/// release; empty means it may be used. Local Bypass matches the EPISODE, not the
/// release, so without this it served the profile 5 VisionQuest copy (green in VLC)
/// over the hybrid the ranker had put first, and could as well serve a dub or a cam.
///
/// The copy is judged as itself when it is one of the listed releases, so Torrentio's
/// language flags count too; otherwise by its file and folder names.
fn on_disk_copy_judged_worse(
    search: &crate::search::SearchResult,
    chosen: &crate::search::TorrentResult,
    path: &std::path::Path,
    transcoding: bool,
) -> Vec<&'static str> {
    let name = |p: Option<&std::ffi::OsStr>| {
        p.map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let file = name(path.file_name());
    let dir = name(path.parent().and_then(|p| p.file_name()));
    let listed = search
        .results
        .iter()
        .find(|r| same_release_name(&r.title, &file))
        .cloned();
    let on_disk = listed.unwrap_or_else(|| {
        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        crate::search::result_for_file_on_disk(&file, &dir, bytes, &chosen.quality)
    });
    let show = search.show.as_ref();
    crate::search::on_disk_copy_worse_on(
        &search.results,
        chosen,
        &on_disk,
        crate::search::RankOpts {
            transcoding,
            original_language: show.and_then(|s| s.original_language.as_deref()),
            pref: crate::search::QualityPref::Auto,
            runtime_min: show.and_then(|s| s.runtime_min),
        },
    )
}

/// Whether a listed release's name and a file name on disk are the same release:
/// equal once case and a video extension are set aside (Torrentio sometimes lists
/// the name without the extension the file carries).
fn same_release_name(listed: &str, file: &str) -> bool {
    let stem = |s: &str| {
        let s = s.trim().to_lowercase();
        for ext in [".mkv", ".mp4", ".m4v", ".avi", ".ts"] {
            if let Some(b) = s.strip_suffix(ext) {
                return b.to_string();
            }
        }
        s
    };
    !file.is_empty() && stem(listed) == stem(file)
}

pub(crate) fn bypass_size_is_acceptable(have: u64, want: u64) -> bool {
    if want == 0 || have == 0 {
        return true;
    }
    have >= (want as f64 * MIN_BYPASS_SIZE_FRACTION) as u64
}

fn resolve_local_file_for_result(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
) -> Option<(std::path::PathBuf, String)> {
    resolve_local_file_impl(state, rid, false, pin)
}

/// Like `resolve_local_file_for_result` but IGNORES the result's expected size.
/// Used by the VLC path once librqbit reports the selected file FINISHED: a
/// season-pack episode's on-disk size won't match the result's (whole-pack)
/// size, so the strict resolver misses it — but a finished torrent IS complete,
/// so the lenient (non-sparse, title+quality) match is safe and lets us serve
/// the file STATICALLY (fully seekable) instead of via the progressive
/// FileStream (which VLC seeking storms/restarts on — 2026-08-02 Fargo).
fn resolve_local_file_lenient(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
) -> Option<(std::path::PathBuf, String)> {
    resolve_local_file_impl(state, rid, true, pin)
}

fn resolve_local_file_impl(
    state: &SharedState,
    rid: usize,
    ignore_size: bool,
    pin: VlcPin<'_>,
) -> Option<(std::path::PathBuf, String)> {
    let search = vlc_search(state, pin)?;
    let r = search.results.iter().find(|r| r.id == rid)?;
    let title = bypass_match_title(
        search.show.as_ref().map(|s| s.title.as_str()),
        search.searching.as_ref().map(|e| (e.season, e.episode)),
        &r.title,
    );
    let expected_bytes = if ignore_size {
        0
    } else {
        parse_size_to_bytes(&r.size).unwrap_or(0)
    };
    let corrupt = AppState::load(&state.state_dir).corrupt_files;
    let mut roots = vec![resolve_media_dir(state)];
    roots.extend(state.config.library_dirs());
    let path = first_local_bypass_match(
        &roots,
        &title,
        Some(r.quality.as_str()),
        expected_bytes,
        &corrupt,
    )?;
    // DOWNGRADE FLOOR (2026-09-05). Bypass matches on title + year + quality, so
    // "the same episode" is all it ever checked — and it would happily serve a
    // 1.05 GB rip in place of the 5.09 GB release the ranker had just chosen.
    // Measured tonight: the log read `expected 5465345884B` and handed VLC a
    // 1.00 GB x265, which is the exact ~2.1 Mbps encode the whole bitrate tier
    // exists to avoid. Every quality improvement upstream was invisible,
    // because whatever was already cached won.
    //
    // This SUPERSEDES the 2026-06-30 removal of the ±25% size window rather
    // than reverting it. That removal was right for its premise — "size-vs-
    // ranked-torrent carried no reliable signal" — and that premise is what
    // changed: size IS the quality signal now, it is literally what `size_tier`
    // ranks on. What comes back is not the old symmetric window but a ONE-SIDED
    // floor, which keeps the case that removal was protecting: a release a few
    // hundred MB smaller than the ranked one (the Apr-15 FLUX remux, ~0.93) is
    // still the same encode class and still bypasses. Only a real downgrade is
    // refused, and refusing it costs a download, never a failure.
    //
    // Applied HERE rather than inside the matcher so it covers the lenient
    // resolver too. The lenient one passes expected_bytes = 0 to skip the strict
    // ±1% match, and would otherwise re-admit through the back door exactly the
    // file the strict path had just refused.
    if let Some(want) = parse_size_to_bytes(&r.size).filter(|b| *b > 0) {
        let (_, have) = phys_logical_bytes(&path);
        if !bypass_size_is_acceptable(have, want) {
            tracing::info!(
                "Local Bypass: on-disk {:?} is {}B against the chosen release's {}B \
                 ({:.0}%) — too small to substitute, downloading the ranked one",
                path,
                have,
                want,
                have as f64 / want as f64 * 100.0
            );
            return None;
        }
    }
    // One judge for the list and the disk: the copy may not be worse than the chosen
    // release in any part of the ranker's class. The VLC path is a native target.
    let worse = on_disk_copy_judged_worse(&search, r, &path, false);
    if !worse.is_empty() {
        tracing::info!(
            "Local Bypass: on-disk {:?} is worse than the chosen release on {} — not \
             substituting, using the ranked one",
            path,
            worse.join(", ")
        );
        return None;
    }
    let name = title.replace(['/', '\\'], "-");
    Some((path, name))
}

/// Resolve a search-result id to `(magnet, file_index, display_title)`,
/// REGARDLESS of download state. Lets the VLC endpoints work for fresh, partial,
/// and fully-downloaded sources alike.
/// The infohash of a result, for pinning a VLC URL to CONTENT rather than to a
/// position. See `remap_id_by_infohash`.
fn infohash_for_result(state: &SharedState, rid: usize) -> Option<(String, Option<u32>)> {
    let search = AppState::load_last_search(&state.state_dir)?;
    let r = search.results.iter().find(|r| r.id == rid)?;
    if r.info_hash.is_empty() {
        return None;
    }
    Some((r.info_hash.clone(), r.file_index))
}

/// How long a pinned VLC search is kept addressable after its last use.
///
/// Long enough to outlive the wait it exists for — a thin 4K swarm took over an
/// hour on 2026-09-20 — and short enough that the map cannot grow without
/// bound. Every read refreshes it, so an actively-polled play never expires.
const VLC_INTENT_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Most VLC plays a session can hold open at once before the oldest is dropped.
const VLC_INTENT_MAX: usize = 8;

/// Which file a VLC request is for: the torrent, and the file inside it.
///
/// One value rather than two loose `Option`s threaded side by side through
/// twenty call sites, where transposing them would compile and quietly resolve
/// the wrong episode — the exact failure this type exists to prevent.
#[derive(Clone, Copy, Default)]
pub(crate) struct VlcPin<'a> {
    pub ih: Option<&'a str>,
    pub fi: Option<u32>,
}

impl<'a> VlcPin<'a> {
    fn from_query(q: &'a VlcPinQuery) -> Self {
        Self {
            ih: q.ih.as_deref().filter(|s| !s.is_empty()),
            fi: q.fi,
        }
    }
    fn identity(&self) -> Option<String> {
        self.ih.map(|h| vlc_pin_key(h, self.fi))
    }
}

/// The identity a VLC play is pinned under: the torrent AND the file inside it.
///
/// An infohash alone is the TORRENT, and a season pack is one torrent holding a
/// whole season — so every episode of a pack shares it. Keying on the infohash
/// alone therefore collapses them: on 2026-09-28, an episode watched from a pack
/// pinned the search under the pack's hash, and the next episode's play found
/// that pin and replayed the one already seen, instantly and with the previous
/// episode's title. It held for three weeks because a single-file release makes
/// torrent and file the same thing, which is exactly what made the assumption
/// invisible.
///
/// `file_index` is Torrentio's index of the video inside the torrent, so
/// (infohash, file_index) names the thing a play is actually FOR. Absent index
/// keeps its own slot rather than colliding with file 0: a release with no index
/// is the whole-torrent case, which is a different thing to ask for.
fn vlc_pin_key(ih: &str, fi: Option<u32>) -> String {
    match fi {
        Some(i) => format!("{}:{}", ih.to_ascii_lowercase(), i),
        None => format!("{}:whole", ih.to_ascii_lowercase()),
    }
}

/// The result list a VLC request should resolve against.
///
/// With a pin identity, the copy taken when that play began; without one, or for
/// a file nobody pinned, the live `last_search` exactly as before. So an
/// in-flight play keeps naming the release it was started for no matter how many
/// searches run underneath it, and every other caller is unaffected.
fn vlc_search(state: &SharedState, pin: VlcPin<'_>) -> Option<crate::search::SearchResult> {
    if let Some(key) = pin.identity() {
        let mut pins = lock_recover(&state.vlc_intents);
        pins.retain(|_, (seen, _, _)| seen.elapsed() < VLC_INTENT_TTL);
        if let Some((_, group, search)) = pins.get(&key) {
            let (group, search) = (*group, search.clone());
            // In use: keep the WHOLE group alive, since a rotation walks its siblings.
            let now = Instant::now();
            for (seen, g, _) in pins.values_mut() {
                if *g == group {
                    *seen = now;
                }
            }
            return Some(search);
        }
    }
    AppState::load_last_search(&state.state_dir)
}

/// Take the copy, the first time a VLC request names a release.
///
/// Called from the readiness poll, which is the first thing every VLC play does
/// and which repeats — so the snapshot is taken while `last_search` still holds
/// the release, and re-taking it later is a no-op. A release absent from the
/// current search is NOT pinned: there is nothing trustworthy to copy, and the
/// positional fallback is then no worse than it has always been.
fn pin_vlc_search(state: &SharedState, pin: VlcPin<'_>) {
    let (Some(raw), Some(key)) = (pin.ih, pin.identity()) else {
        return;
    };
    {
        let pins = lock_recover(&state.vlc_intents);
        if pins.contains_key(&key) {
            return;
        }
    }
    let Some(search) = AppState::load_last_search(&state.state_dir) else {
        return;
    };
    // The pinned copy must actually contain the FILE being asked for, not merely
    // its torrent — otherwise a season pack pins on its first episode and every
    // later one inherits that stale search.
    if !search
        .results
        .iter()
        .any(|r| r.info_hash.eq_ignore_ascii_case(raw) && r.file_index == pin.fi)
    {
        return;
    }
    let mut pins = lock_recover(&state.vlc_intents);
    pins.retain(|_, (seen, _, _)| seen.elapsed() < VLC_INTENT_TTL);
    // The bound counts SEARCHES (groups), not releases: one group holds a key per
    // release of the list it was taken from.
    let mut group_ages: HashMap<u64, std::time::Duration> = HashMap::new();
    for (seen, g, _) in pins.values() {
        let age = seen.elapsed();
        let e = group_ages.entry(*g).or_insert(age);
        *e = (*e).min(age);
    }
    let ages: Vec<(String, std::time::Duration)> = group_ages
        .into_iter()
        .map(|(g, a)| (g.to_string(), a))
        .collect();
    for victim in pins_to_evict(&ages, VLC_INTENT_MAX) {
        if let Ok(g) = victim.parse::<u64>() {
            pins.retain(|_, (_, pg, _)| *pg != g);
        }
    }
    static NEXT_GROUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let group = NEXT_GROUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Pin EVERY release of this list, not only the one asked for. The remote walks
    // to the next-ranked source when one is dead, and that source is first asked
    // for minutes later, by when another search may have replaced `last_search`
    // (2026-11-16: Search Party's second source met a Furious search, was found
    // absent, fell back to its position, and VLC opened Furious).
    let added = pin_every_release(&mut pins, group, &search);
    tracing::info!(
        "VLC: pinned the result list for {} ({} releases) — later searches cannot repoint this play",
        key,
        added
    );
}

/// Store one copy of `search` under the key of every release in it that has no
/// pin yet; returns how many keys were added. A release already pinned keeps the
/// copy it has. Pure, so the rotation case is testable without a live server.
fn pin_every_release(
    pins: &mut HashMap<String, (Instant, u64, crate::search::SearchResult)>,
    group: u64,
    search: &crate::search::SearchResult,
) -> usize {
    let now = Instant::now();
    let mut added = 0usize;
    for r in &search.results {
        let k = vlc_pin_key(&r.info_hash, r.file_index);
        if let std::collections::hash_map::Entry::Vacant(v) = pins.entry(k) {
            v.insert((now, group, search.clone()));
            added += 1;
        }
    }
    added
}

/// Which pins must go so that one more fits under `max`, oldest-used first.
///
/// Pure so the bound is provable without a live server. Age is time SINCE LAST
/// USE, not since creation — an hour-long wait touches its pin on every poll, so
/// the play still being waited on is the last thing that can be dropped.
pub(crate) fn pins_to_evict(ages: &[(String, std::time::Duration)], max: usize) -> Vec<String> {
    if max == 0 {
        return ages.iter().map(|(k, _)| k.clone()).collect();
    }
    if ages.len() < max {
        return Vec::new();
    }
    let mut by_age: Vec<&(String, std::time::Duration)> = ages.iter().collect();
    by_age.sort_by(|a, b| b.1.cmp(&a.1)); // oldest first
    by_age
        .into_iter()
        .take(ages.len() - max + 1)
        .map(|(k, _)| k.clone())
        .collect()
}

/// Translate a VLC URL's result id back to whatever id that RELEASE occupies now.
///
/// Result ids are positional against a single mutable `last_search`, so any new
/// search — from the remote, another device, or a diagnostic — silently
/// repoints every in-flight `/vlc/{id}/…` URL at a different release. VLC is
/// launched with `--http-reconnect` and re-requests that exact URL on every
/// reconnect and seek, so a mid-film search could hand it a different film.
///
/// Observed 2026-09-04: while an episode was playing from `/vlc/4/`, searches
/// run in the same minutes moved id 4 from a 4.88 GB release to a 2.36 GB one,
/// visible in the log as the expected size changing under a live stream. It
/// kept working only because Local Bypass matches on TITLE and both releases
/// were the same episode — luck, not design.
///
/// So the playlist now embeds `&ih=<infohash>` and this maps it back to the
/// current id. Falls back to the positional id (with a warning) when the
/// release has left `last_search` entirely, which is no worse than before.
fn remap_id_by_infohash(state: &SharedState, rid: usize, pin: VlcPin<'_>) -> usize {
    let (Some(ih), fi) = (pin.ih, pin.fi) else {
        return rid;
    };
    let Some(search) = vlc_search(state, pin) else {
        return rid;
    };
    let short = &ih[..8.min(ih.len())];
    let rows: Vec<(usize, &str, Option<u32>)> = search
        .results
        .iter()
        .map(|r| (r.id, r.info_hash.as_str(), r.file_index))
        .collect();
    match pick_id_for_file(&rows, rid, ih, fi) {
        PinOutcome::Unchanged => rid,
        PinOutcome::Remapped(new_id) => {
            tracing::warn!(
                "VLC: #{} no longer names {}:{:?} (last_search changed mid-stream) — remapped to #{}",
                rid, short, fi, new_id
            );
            new_id
        }
        PinOutcome::Absent => {
            tracing::warn!(
                "VLC: {}:{:?} is absent from the current last_search — falling back to positional #{}",
                short, fi, rid
            );
            rid
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PinOutcome {
    /// The id still names the pinned release.
    Unchanged,
    /// The release moved; this is where it lives now.
    Remapped(usize),
    /// The release is not in the current search at all — the caller keeps the
    /// positional id, which is exactly the old behaviour and no worse.
    Absent,
}

/// Pure core of `remap_id_by_infohash`, so the decision is testable without a
/// live server state.
///
/// Matches on the torrent AND the file inside it. Infohash alone was enough for
/// as long as every release was one file; a season pack is one torrent holding a
/// season, so on 2026-09-28 an id carrying the pack's hash matched the pack's
/// FIRST episode and played that instead of the one clicked.
///
/// A caller that sends no file index (an older VLC replaying a stored URL) still
/// matches on the hash alone, which is right for the single-file case it came
/// from and no worse than it ever was.
pub(crate) fn pick_id_for_file(
    rows: &[(usize, &str, Option<u32>)],
    rid: usize,
    ih: &str,
    fi: Option<u32>,
) -> PinOutcome {
    let names_it =
        |h: &str, f: Option<u32>| h.eq_ignore_ascii_case(ih) && (fi.is_none() || f == fi);
    if rows.iter().any(|(id, h, f)| *id == rid && names_it(h, *f)) {
        return PinOutcome::Unchanged;
    }
    match rows.iter().find(|(_, h, f)| names_it(h, *f)) {
        Some((id, _, _)) => PinOutcome::Remapped(*id),
        None => PinOutcome::Absent,
    }
}

fn resolve_result_for_vlc(
    state: &SharedState,
    rid: usize,
    pin: VlcPin<'_>,
) -> Option<(String, Option<u32>, String, String, Option<String>)> {
    let search = vlc_search(state, pin)?;
    let r = search.results.iter().find(|r| r.id == rid)?;
    let title = bypass_match_title(
        search.show.as_ref().map(|s| s.title.as_str()),
        search.searching.as_ref().map(|e| (e.season, e.episode)),
        &r.title,
    );
    // spela's audio rule: play the title's ORIGINAL language, never a dub. VLC
    // picks by track language tag, so pass original_language as a 2+3-letter
    // preference list (`--audio-language` / #EXTVLCOPT). Default English.
    let orig = search
        .show
        .as_ref()
        .and_then(|s| s.original_language.clone())
        .unwrap_or_else(|| "en".to_string());
    // When the releases showed the original audio is labelled by another spoken
    // language (Pachinko: Korean, where TMDB says English), TMDB's language is
    // asked for second: a file with neither then falls to its default track,
    // but one with an English track never does (2026-12-04).
    let mut audio_pref = vlc_audio_lang_pref(&orig);
    if let Some(tmdb) = search
        .show
        .as_ref()
        .and_then(|s| s.tmdb_original_language.as_deref())
        .filter(|t| !t.eq_ignore_ascii_case(&orig))
    {
        audio_pref.push(',');
        audio_pref.push_str(&vlc_audio_lang_pref(tmdb));
    }
    Some((
        r.magnet.clone(),
        r.file_index,
        title.replace(['/', '\\'], "-"),
        audio_pref,
        search.show.as_ref().and_then(|s| s.imdb_id.clone()),
    ))
}

/// Map a TMDB original_language to a VLC `--audio-language` preference list (2+3
/// letter, since embedded tracks are tagged either way). VLC tries them in order
/// and picks the first matching track — so a Polish release of an English
/// original still plays English. Unknown codes pass through as-is.
fn vlc_audio_lang_pref(orig: &str) -> String {
    match orig.to_ascii_lowercase().as_str() {
        "en" | "eng" => "en,eng",
        "da" | "dan" => "da,dan",
        "ja" | "jpn" => "ja,jpn",
        "ko" | "kor" => "ko,kor",
        "sv" | "swe" => "sv,swe",
        "fr" | "fre" | "fra" => "fr,fre,fra",
        "de" | "ger" | "deu" => "de,ger,deu",
        "es" | "spa" => "es,spa",
        "it" | "ita" => "it,ita",
        "no" | "nor" => "no,nor",
        "nl" | "dut" | "nld" => "nl,dut,nld",
        other => return other.to_string(),
    }
    .to_string()
}

/// `GET /vlc/{id}/stream` — stream a source to VLC with HTTP Range, for ALL
/// three states:
///   1. fully-downloaded  → serve the on-disk file (fastest, fully seekable);
///   2. partially-downloaded → resume + serve the librqbit FileStream
///      (downloaded pieces served immediately, missing pieces block until
///      fetched — VLC buffers);
///   3. totally-fresh → start the torrent, then serve progressively.
/// VLC decodes HEVC/Dolby-Vision natively. LAN-scoped (Host-allowlist applies);
/// serving an already-managed torrent's FileStream is bytes-only (no SSRF — the
/// magnet was validated at start), so it needs no loopback gate.
/// `POST /vlc/control` — enqueue a VLC control command for the Mac-side
/// `spela-vlc-bridge` to apply (spela can't reach the Mac's loopback VLC).
/// Body `{"cmd":"pause"|"resume"|"seek"|"stop", "val":"<secs>"?}`. The watcher
/// drains via `/vlc/pending` on its next tick (~1s) and issues the VLC
/// `?command=pl_forcepause|pl_forceresume|seek&val=..|pl_stop`.
async fn handle_vlc_control(
    State(state): State<SharedState>,
    Json(cmd): Json<Value>,
) -> Json<Value> {
    // Pressing Stop IS a teardown signal, and spela sees it — it was previously relayed
    // to VLC and otherwise ignored. It is not available on every watch (the stream can
    // simply end, or VLC can be closed), which is exactly why the thresholds above must
    // stand on their own; but when it IS present it is the most reliable statement of
    // intent available, so honour it: a deliberate stop past the watched mark means the
    // viewer is done, and the place should not linger in the Continue rail.
    if cmd.get("cmd").and_then(|c| c.as_str()) == Some("stop") {
        let pos = lock_recover(&state.live_position).clone();
        if let Some(p) = pos {
            if p.dur > 0.0
                && (p.abs_secs >= p.dur * crate::state::HWM_CLEAR_FRACTION
                    || p.abs_secs >= p.dur - crate::state::HWM_CLEAR_TAIL_SECS)
            {
                let mut app = AppState::load(&state.state_dir);
                let key = app.reset_position(None, Some(p.title.clone()));
                let _ = app.save(&state.state_dir);
                tracing::info!(
                    "vlc: explicit stop at {:.0}s of {:.0}s — clearing '{}' from Continue",
                    p.abs_secs,
                    p.dur,
                    key
                );
            }
        }
    }
    // STAMP THE COMMAND WITH THE STREAM IT IS FOR (2026-09-13).
    //
    // The queue held bare commands, so one had no way of saying which playback it
    // belonged to. A `stop` issued for Vesper sat in the queue, the bridge drained it
    // after Deadloch's VLC had already launched, and quitting kills every VLC — so the
    // wrong film's Stop killed the next one, seconds after it opened.
    //
    // The title travels with the command and the bridge drops anything that does not
    // match what it is currently tracking. Belt to the braces of clearing the queue on
    // `/vlc/gone`: either alone would have prevented this, and a command that outlives
    // its stream is worth refusing twice.
    let mut cmd = cmd;
    if let Some(obj) = cmd.as_object_mut() {
        if !obj.contains_key("title") {
            if let Some(t) = lock_recover(&state.live_position)
                .as_ref()
                .map(|p| p.title.clone())
            {
                obj.insert("title".into(), Value::String(t));
            }
        }
    }
    let mut q = lock_recover(&state.vlc_commands);
    // Cap the queue so a watcher that isn't running (VLC closed) can't let
    // commands accumulate unbounded.
    if q.len() < 32 {
        q.push(cmd);
    }
    Json(json!({ "ok": true }))
}

/// Work out the NEXT episode after the one whose title is given.
///
/// Pure so the decision is testable without a running VLC. Returns the next episode's
/// `SxxExx` within the same season — deliberately NOT crossing a season boundary, because
/// the next season's episode count is not knowable from the title alone and guessing
/// would enqueue something that does not exist.
pub fn next_episode_marker(title: &str) -> Option<(String, String)> {
    let (_, season, episode) = crate::search::parse_episode_markers(title);
    let (s, e) = (season?, episode?);
    // The SHOW name comes from `clean_title_for_tmdb`, which truncates at the scene
    // stop-token, NOT from parse_episode_markers — that only removes the SxxExx and
    // leaves the release junk, so a real name yielded
    // "Star.City..1080p.HEVC.x265-MeGusta S01E02" and matched nothing on disk.
    let show = crate::search::clean_title_for_tmdb(title);
    if show.trim().is_empty() {
        return None;
    }
    Some((show, crate::following::fmt_se(s, e + 1)))
}

/// `GET /vlc/pending` — the watcher drains all queued VLC commands (returns +
/// clears). Returns `{"cmds":[{"cmd":..,"val":..}, ...]}`.
/// Percent-encode a query-string component. Small and local: spela has no url crate, and
/// the one caller needs only this.
fn urlencode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `GET /vlc/episode/stream?title=<show SxxExx>` — serve a COMPLETE local episode by
/// title, for an item VLC has been handed via `in_enqueue`.
///
/// Resolution happens HERE, from the title, through the same Local-Bypass matcher the
/// rest of the server uses. The enqueued URL therefore never contains a filesystem path,
/// so there is nothing for a traversal attempt to aim at, and the file served is by
/// definition one spela already matched to a known episode.
async fn handle_vlc_episode_stream(
    State(state): State<SharedState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let title = params.get("title").map(|s| s.as_str()).unwrap_or("");
    if title.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "title required").into_response();
    }
    let mut roots = vec![resolve_media_dir(&state)];
    roots.extend(state.config.library_dirs());
    let corrupt = AppState::load(&state.state_dir).corrupt_files;
    match first_local_bypass_match(&roots, title, None, 0, &corrupt) {
        Some(path) if is_physically_full(&path, 0) => {
            serve_static_with_range(path, "video/x-matroska", &headers).await
        }
        _ => (axum::http::StatusCode::NOT_FOUND, "no complete local file").into_response(),
    }
}

/// `POST /vlc/enqueue-next` — line the NEXT episode up inside the RUNNING VLC.
///
/// Fredrik's idea, and better than the Chromecast queue's shape: rather than stopping and
/// relaunching, VLC's own `in_enqueue` appends to its playlist. Verified 2026-08-28
/// against a live headless VLC — the current item keeps playing untouched and VLC
/// advances to the appended one BY ITSELF at end of file, so there is no relaunch and no
/// gap between episodes.
///
/// LOCAL-ONLY BY DESIGN, for now. It enqueues only an episode that is already complete on
/// disk, because an enqueued URL that is not ready yet would hand VLC a stalling stream
/// with no way to report why. Searching for a torrent here would also clobber
/// `last_search`, which `play N` depends on — so a not-yet-downloaded next episode
/// answers honestly instead of guessing.
async fn handle_vlc_enqueue_next(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    // Prefer the caller's title; fall back to whatever VLC is currently reporting.
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| {
            lock_recover(&state.live_position)
                .as_ref()
                .map(|p| p.title.clone())
        })
        .unwrap_or_default();
    Json(enqueue_next_episode(&state, &title))
}

/// Resolve the next episode and hand the bridge an `enqueue` command.
///
/// Shared by the manual endpoint and the automatic fire at completion so the two can
/// never drift apart.
fn enqueue_next_episode(state: &SharedState, title: &str) -> Value {
    let Some((show, next_se)) = next_episode_marker(title) else {
        return json!({"ok": false, "error": "no SxxExx in the current title"});
    };
    let wanted = format!("{} {}", show.trim(), next_se);

    let mut roots = vec![resolve_media_dir(state)];
    roots.extend(state.config.library_dirs());
    let corrupt = AppState::load(&state.state_dir).corrupt_files;
    let Some(path) = first_local_bypass_match(&roots, &wanted, None, 0, &corrupt) else {
        return json!({
            "ok": false, "next": wanted,
            "error": "next episode is not downloaded yet"
        });
    };
    if !is_physically_full(&path, 0) {
        return json!({
            "ok": false, "next": wanted,
            "error": "next episode is still downloading"
        });
    }

    // The URL carries the TITLE, never a path. `/vlc/episode/stream` re-resolves it
    // server-side through the same matcher, so no client-supplied filesystem path is ever
    // honoured and a traversal attempt has nothing to aim at.
    let url = format!(
        "http://{}:{}/vlc/episode/stream?title={}",
        state.config.stream_host,
        state.config.port,
        urlencode_component(&wanted)
    );
    {
        let mut q = lock_recover(&state.vlc_commands);
        if q.len() < 32 {
            q.push(json!({"cmd": "enqueue", "val": url}));
        }
    }
    tracing::info!("vlc: enqueued '{}' into the running playlist", wanted);
    json!({"ok": true, "next": wanted})
}

async fn handle_vlc_pending(State(state): State<SharedState>) -> Json<Value> {
    let cmds: Vec<Value> = std::mem::take(&mut *lock_recover(&state.vlc_commands));
    Json(json!({ "cmds": cmds }))
}

/// 2026-08-04: reap idle VLC torrents. When a NEW Open-in-VLC stream starts a
/// torrent, stop every PREVIOUSLY-started VLC torrent (you watch one thing at a
/// time) — freeing their peer connections + file descriptors so per-play torrents
/// can't accumulate into an EMFILE (the FD-exhaustion leak the 524288 limit only
/// papered over). Keeps the downloaded data on disk (`delete_files=false`) for
/// Local-Bypass reuse; stops are spawned fire-and-forget so serving isn't blocked.
/// `POST /vlc/gone` — the Mac-side bridge reporting that VLC has QUIT.
///
/// The bridge polls VLC's own HTTP interface every second, so a quit VLC is
/// connection-refused: unambiguous, and a wholly different signal from
/// `vlc_active`, which is only byte-fetch freshness and goes quiet whenever VLC
/// buffers ahead. That ambiguity is why the Now-view used to wait for a human
/// to press Stop on a player that had already exited.
///
/// Two things happen. The live cell is flagged so the remote can tear its
/// Now-view down by itself, and the torrent this watch started is STOPPED —
/// until now nothing reaped it, because `reap_previous_vlc_torrents` only fires
/// on the NEXT play, so a finished episode left a torrent running indefinitely.
async fn handle_vlc_gone(State(state): State<SharedState>, Json(body): Json<Value>) -> Json<Value> {
    let title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    // A stale bridge report must not clear a newer stream or reap its torrents.
    let active_title = lock_recover(&state.live_position)
        .as_ref()
        .map(|lp| lp.title.clone());
    if !vlc_gone_matches(&title, active_title.as_deref()) {
        return Json(json!({"ok":true, "flagged":false, "torrents_stopped":0}));
    }
    lock_recover(&state.vlc_commands).clear();
    *lock_recover(&state.vlc_activity) = None;
    *lock_recover(&state.serving_path) = None;
    // Publish gone only AFTER cleanup, so Stop -> Next can safely reuse a season
    // pack. Fire-and-forget cleanup could otherwise pause the newly opened file.
    let stopped = reap_all_vlc_torrents(&state).await;
    let mut flagged = false;
    {
        let mut g = lock_recover(&state.live_position);
        if let Some(lp) = g.as_mut() {
            if Some(&lp.title) == active_title.as_ref() {
                lp.gone = true;
                flagged = true;
            }
        }
    }
    tracing::info!(
        "VLC gone (title={:?}) — now-view flagged={}, {} torrent(s) stopped",
        title,
        flagged,
        stopped
    );
    Json(json!({ "ok": true, "flagged": flagged, "torrents_stopped": stopped }))
}

/// Stop every torrent started for the VLC path. Unlike
/// `reap_previous_vlc_torrents` this keeps none — the player is gone, so there
/// is nothing left for any of them to feed.
fn vlc_gone_matches(reported: &str, active: Option<&str>) -> bool {
    reported.is_empty() || active.is_none() || active == Some(reported)
}

async fn reap_all_vlc_torrents(state: &SharedState) -> usize {
    let to_stop: Vec<u32> = {
        let mut g = lock_recover(&state.vlc_torrents);
        std::mem::take(&mut *g)
    };
    let n = to_stop.len();
    for tid in to_stop {
        match state.torrent_engine.stop(tid, false).await {
            Ok(()) => tracing::info!("vlc-torrent reap: stopped {} (VLC quit)", tid),
            Err(e) => tracing::warn!("vlc-torrent reap: stop {} failed: {}", tid, e),
        }
    }
    n
}

fn reap_previous_vlc_torrents(state: &SharedState, keep: u32) {
    let to_stop: Vec<u32> = {
        let mut g = lock_recover(&state.vlc_torrents);
        let old: Vec<u32> = g.iter().copied().filter(|&t| t != keep).collect();
        *g = vec![keep];
        old
    };
    for tid in to_stop {
        let st = state.clone();
        tokio::spawn(async move {
            match st.torrent_engine.stop(tid, false).await {
                Ok(()) => tracing::info!("vlc-torrent reap: stopped superseded torrent {}", tid),
                Err(e) => tracing::warn!("vlc-torrent reap: stop {} failed: {}", tid, e),
            }
        });
    }
}

/// Query for the VLC id-addressed routes. `ih` pins the URL to a release's
/// CONTENT so a concurrent search cannot repoint a live stream; `al` is the
/// audio-language hint the `vlc://` handler forwards.
#[derive(serde::Deserialize, Default)]
struct VlcPinQuery {
    #[serde(default)]
    ih: Option<String>,
    /// Which file inside that torrent. A season pack is ONE torrent holding a
    /// season, so the hash alone does not name an episode — see `vlc_pin_key`.
    #[serde(default)]
    fi: Option<u32>,
}

/// One remembered start: the cell the spawned task writes into, and when it began.
/// The instant is what lets a failure expire so a recovered swarm can be retried.
pub type StartRecord = (Arc<Mutex<StartState>>, Instant);

/// Where a torrent start has got to, without anybody having to wait for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartState {
    /// Being resolved right now. The caller reports progress instead of blocking.
    InFlight,
    Ready(u32),
    Failed(String),
}

/// How long a failed start is remembered before it may be retried. Shorter than the
/// engine's own dead-magnet memory, which answers instantly anyway, so a retry after
/// this costs nothing while a swarm that has come back to life is still reachable.
const START_FAILURE_MEMORY: std::time::Duration = std::time::Duration::from_secs(60);

/// Start a torrent WITHOUT making the caller wait for it.
///
/// The readiness endpoint used to `await` the start, so the HTTP request itself froze
/// until librqbit either resolved the swarm or gave up — twenty seconds on a dead
/// magnet, and however long a resume's validation pass took on a live one. Nothing else
/// was wrong with it; the whole freeze was that single await. Cancel could not work
/// during it either, because there was nothing listening.
///
/// So the start moves into a task and this reports where it has got to. A source seen
/// before now resolves in a map lookup (see `TorrentEngine::already_managed`), so
/// `InFlight` is usually a single poll; a genuinely new one shows progress instead of a
/// frozen screen, and a dead one still answers `Failed` and lets the remote rotate.
/// Report what is already recorded, or `None` meaning "go and start one".
///
/// Pure, so the POLICY can be tested without a torrent session. The readiness endpoint
/// asks this every ~1.5 s, and getting it wrong means either re-serving a 20-second
/// timeout on every poll or never retrying a swarm that has come back to life.
fn decide_start(existing: Option<(&StartState, std::time::Duration)>) -> Option<StartState> {
    match existing {
        None => None,
        Some((StartState::Failed(_), age)) if age > START_FAILURE_MEMORY => None,
        Some((cur, _)) => Some(cur.clone()),
    }
}

fn begin_or_poll_start(state: &SharedState, magnet: &str, file_index: Option<u32>) -> StartState {
    let mut map = lock_recover(&state.starts);
    let recorded = map
        .get(magnet)
        .map(|(cell, at)| (lock_recover(cell).clone(), at.elapsed()));
    if let Some(answer) = decide_start(recorded.as_ref().map(|(st, age)| (st, *age))) {
        return answer;
    }
    map.remove(magnet);
    let cell = Arc::new(Mutex::new(StartState::InFlight));
    map.insert(magnet.to_string(), (cell.clone(), Instant::now()));
    drop(map);

    let st = state.clone();
    let m = magnet.to_string();
    // Lifetime: bounded by the start itself, which is bounded by METADATA_TIMEOUT.
    // It writes one cell and exits; nothing polls, nothing loops.
    tokio::spawn(async move {
        let outcome = match start_torrent_for_play(&st, &m, file_index).await {
            Ok((tid, _)) => StartState::Ready(tid),
            Err(e) => StartState::Failed(e.to_string()),
        };
        *lock_recover(&cell) = outcome;
    });
    StartState::InFlight
}

/// Stop seeding the episodes Fredrik has already watched.
///
/// Sharing back is the decent default and it is what keeps thin swarms alive, so a
/// finished download goes on seeding. It stops at the point the sharing stops being
/// something he would choose: once he has watched it. Everything else ends when the
/// pruner takes the files.
///
/// The join is the torrent's own name through the same cleaner the search box uses, then
/// the watch ledger. Both directions of a mis-match are harmless, which is why a fuzzy
/// join is acceptable here: guess "watched" wrongly and we merely stop sharing early;
/// guess "unwatched" wrongly and it keeps sharing under a 100 Mbit/s ceiling until the
/// pruner removes it.
/// A release name as the watch ledger would have recorded it.
///
/// The scene name carries the resolution, source, codec and group; the ledger carries
/// "Show SxxExx". `clean_title_for_tmdb` truncates at the first scene stop-token, which
/// is what strips all of that, and `parse_episode_markers` supplies the episode.
fn ledger_title_for_release(release_name: &str) -> String {
    let (_, season, episode) = crate::search::parse_episode_markers(release_name);
    if let (Some(s), Some(e)) = (season, episode) {
        // Cut at the MARKER, not at the scene tokens. `parse_episode_markers` removes
        // only the `SxxExx` and `clean_title_for_tmdb` truncates at the first scene
        // token, so composing them leaves whatever sits between the two — the episode
        // NAME. `The.Diplomat.S03E07.PNG.2160p…` came out as "The Diplomat PNG", which
        // matches nothing in a ledger holding "The Diplomat S03E07". This is the same
        // trap recorded for next-episode enqueue, arrived at from the other direction.
        let upper = release_name.to_ascii_uppercase();
        let marker = format!("S{s:02}E{e:02}");
        if let Some(at) = upper.find(&marker) {
            let show = crate::search::clean_title_for_tmdb(&release_name[..at]);
            // A trailing year goes too. Scene folder names carry it ("Star City (2026)
            // - S01E08 - …") and the ledger never does, because it records what the
            // search box resolved. Safe to strip HERE and nowhere else: this branch runs
            // only when an episode marker was found, so the subject is a TV episode,
            // where a year is decoration. For a film it is identity, and the fallback
            // below leaves it alone.
            let show = show.trim();
            let show = show
                .strip_suffix(')')
                .and_then(|t| t.rfind('(').map(|i| &t[..i]))
                .filter(|head| {
                    show[head.len() + 1..show.len() - 1]
                        .chars()
                        .all(|c| c.is_ascii_digit())
                })
                .unwrap_or(show)
                .trim_end_matches(['-', ' '])
                .trim();
            if !show.is_empty() {
                return format!("{show} S{s:02}E{e:02}");
            }
        }
    }
    crate::search::clean_title_for_tmdb(release_name)
        .trim()
        .to_string()
}

async fn stop_seeding_what_has_been_watched(state: &SharedState) {
    let seeding = state.torrent_engine.finished_and_seeding();
    if seeding.is_empty() {
        return;
    }
    let app = AppState::load(&state.state_dir);
    for (id, name) in seeding {
        // An audiobook is never marked watched, so the ledger test below would let it
        // seed for as long as the server runs. It stops once it is fully downloaded;
        // the files stay for the next listen.
        //
        // It seeds to `book_seed_ratio` times its size first (the owner's ruling,
        // 2026-11-04: one to two times, so the swarm is not leeched from). How FAST it
        // seeds meanwhile is the uplink governor's call, which yields to other traffic.
        let at_once = state.config.stop_upload_when_done;
        let is_book = crate::audiobook::name_of(&state.torrent_engine, id).is_some();
        if at_once {
        } else if is_book {
            let ratio = state.torrent_engine.upload_ratio(id).unwrap_or(0.0);
            if ratio < state.config.book_seed_ratio {
                continue;
            }
        } else {
            // THIS episode, not the show: `has_seen` is per show (right for the
            // recommender) and stopped S01E06 seeding one minute in, because five
            // earlier episodes were in the ledger (2026-11-09).
            let title = ledger_title_for_release(&name);
            if title.is_empty() || !app.has_watched_exactly(&title) {
                continue;
            }
        }
        let why = if at_once {
            "finished, and stop_upload_when_done is set"
        } else if is_book {
            "audiobook seeded to its ratio"
        } else {
            "already watched"
        };
        match state.torrent_engine.pause_seeding(id).await {
            Ok(()) => tracing::info!(
                "librqbit: stopped seeding torrent {} ({}) — {}",
                id,
                name,
                why
            ),
            Err(e) => tracing::debug!("librqbit: could not stop seeding torrent {}: {}", id, e),
        }
    }
}

/// A partial file for this result that ANOTHER torrent is already fetching.
///
/// Returns the torrent to stream from and the file's index inside it, having
/// un-paused it so the holes actually fill.
///
/// The identity guard is the Bypass matcher itself, unchanged: `resolve_local_file_*`
/// matches a release by inner-file name and size, so adopting these bytes cannot hand
/// over a different copy of the episode than the one clicked — the failure this project
/// has now hit three times in one week, from Local Bypass, from the ranker's racer, and
/// nearly from here.
///
/// Only for INCOMPLETE files. A complete one is served statically by the caller's first
/// branch, which is both faster and fully seekable.
async fn adopt_owning_torrent(
    state: &SharedState,
    id: usize,
    pin: VlcPin<'_>,
) -> Option<(u32, Option<u32>)> {
    let (path, _) = resolve_local_file_lenient(state, id, pin)?;
    if is_physically_full(&path, 0) {
        return None;
    }
    let (tid, file_idx) = state.torrent_engine.owner_of(&path)?;
    if let Err(e) = state.torrent_engine.resume_for(tid, file_idx).await {
        tracing::warn!("VLC: could not resume owning torrent {}: {}", tid, e);
        return None;
    }
    tracing::info!(
        "VLC: result #{} → torrent {} already holds {:?} (file {}) — streaming from it",
        id,
        tid,
        path,
        file_idx
    );
    Some((tid, Some(file_idx as u32)))
}

async fn handle_vlc_stream(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<usize>,
    axum::extract::Query(pin): axum::extract::Query<VlcPinQuery>,
    headers: HeaderMap,
) -> axum::response::Response {
    pin_vlc_search(&state, VlcPin::from_query(&pin));
    let id = remap_id_by_infohash(&state, id, VlcPin::from_query(&pin));
    // 2026-07-28: stamp VLC activity so /status can report vlc_active — this path
    // serves VLC directly and never creates a CurrentStream.
    if let Some((_, _, name, _, imdb)) =
        resolve_result_for_vlc(&state, id, VlcPin::from_query(&pin))
    {
        // The name and IMDb ID must come from the SAME pinned source snapshot.
        *lock_recover(&state.vlc_activity) = Some((Instant::now(), name, imdb));
    }
    // Name the bytes, and probe them. Both are cheap and idempotent: the probe
    // returns early if this path is already cached, so a per-Range-request serve
    // costs one map lookup.
    if let Some((path, _)) = resolve_local_file_for_result(&state, id, VlcPin::from_query(&pin))
        .or_else(|| resolve_local_file_lenient(&state, id, VlcPin::from_query(&pin)))
    {
        *lock_recover(&state.serving_path) = Some(path.to_string_lossy().to_string());
    }
    spawn_media_probe(&state, id, VlcPin::from_query(&pin));
    // 1. Complete file on disk (strict match) → serve directly (fully seekable).
    if let Some((path, _)) = resolve_local_file_for_result(&state, id, VlcPin::from_query(&pin)) {
        tracing::info!(
            "VLC: result #{} → complete local file {:?} (range={:?})",
            id,
            path,
            headers.get("range")
        );
        return serve_static_with_range(path, "video/x-matroska", &headers).await;
    }
    // 1.5. An INCOMPLETE file for this release that another torrent already holds —
    // the season-pack case. Adopting it skips the swarm entirely, which is the whole
    // point when the clicked release's own swarm is dead.
    let adopted = adopt_owning_torrent(&state, id, VlcPin::from_query(&pin)).await;
    // 2/3. Partial or fresh → start/resume the torrent + serve its FileStream.
    let (tid, file_index) = match adopted {
        Some(pair) => pair,
        None => {
            let Some((magnet, file_index, _, _, _)) =
                resolve_result_for_vlc(&state, id, VlcPin::from_query(&pin))
            else {
                return (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(json!({"error": "Result not found — search again."})),
                )
                    .into_response();
            };
            if magnet.is_empty() {
                return (
                    axum::http::StatusCode::CONFLICT,
                    Json(json!({"error": "No magnet for this source."})),
                )
                    .into_response();
            }
            match start_torrent_for_play(&state, &magnet, file_index).await {
                Ok((tid, _url)) => (tid, file_index),
                Err(e) => {
                    tracing::warn!("VLC: torrent start failed for #{}: {}", id, e);
                    return (
                        axum::http::StatusCode::BAD_GATEWAY,
                        Json(json!({"error": format!("Couldn't start torrent: {}", e)})),
                    )
                        .into_response();
                }
            }
        }
    };
    reap_previous_vlc_torrents(&state, tid);
    // 2026-08-03: if the selected file is FULLY downloaded, serve it STATICALLY
    // (fully seekable) rather than via the progressive FileStream. The strict
    // complete-file resolver above misses a season-pack episode (its on-disk size
    // ≠ the result's whole-pack size), so a finished season-pack landed on the
    // FileStream — and VLC seeking on the FileStream stormed/restarted (2026-08-02
    // Fargo: ~20 reopens in 7s, playhead reset to the start on skip). A finished
    // torrent IS complete on disk, so the size-lenient match is safe.
    if state
        .torrent_engine
        .progress(tid)
        .map(|p| p.finished)
        .unwrap_or(false)
    {
        if let Some((path, _)) = resolve_local_file_lenient(&state, id, VlcPin::from_query(&pin)) {
            tracing::info!(
                "VLC: result #{} → finished torrent {} served as STATIC file {:?} (range={:?})",
                id,
                tid,
                path,
                headers.get("range")
            );
            return serve_static_with_range(path, "video/x-matroska", &headers).await;
        }
    }
    // Prime the first + last pieces (MKV Cues / header) so VLC's container probe
    // succeeds on a partial torrent instead of hanging on the not-yet-downloaded tail
    // (2026-08-03 "4K waits forever"). Only on the initial open (no Range / bytes=0-),
    // so per-seek re-requests don't pile up prefetch tasks.
    let is_initial_open = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|r| r == "bytes=0-");
    if is_initial_open {
        state
            .torrent_engine
            .prefetch_ends(tid, file_index.unwrap_or(0) as usize);
    }
    // On a mid-file SEEK (a resume homing past the head), prioritize a window from
    // the requested offset so the download focuses there instead of starving VLC
    // (2026-08-03 Fargo resume-to-41min froze with byte ~3.1 GB not downloaded).
    if let Some(off) = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .and_then(|r| {
            r.strip_prefix("bytes=")
                .and_then(|s| s.split('-').next())
                .and_then(|n| n.parse::<u64>().ok())
        })
    {
        if off > 8 * 1024 * 1024 {
            state
                .torrent_engine
                .prefetch_at(tid, file_index.unwrap_or(0) as usize, off);
        }
    }
    tracing::info!(
        "VLC: result #{} → torrent {} FileStream (progressive) (range={:?})",
        id,
        tid,
        headers.get("range")
    );
    match crate::torrent_stream::serve_torrent_stream(
        &state.torrent_engine,
        tid,
        file_index.unwrap_or(0) as usize,
        &headers,
    )
    .await
    {
        Ok(resp) => resp,
        Err(sc) => (
            sc,
            Json(json!({"error": "Torrent stream not ready yet — retry in a moment."})),
        )
            .into_response(),
    }
}

/// Where a readiness poll spends its time. The page can move only when a poll answers, so one that
/// takes over a second says which step took it.
struct PollSteps {
    id: usize,
    started: Instant,
    last: Instant,
    slow: Vec<String>,
}

impl PollSteps {
    fn new(id: usize) -> Self {
        let now = Instant::now();
        Self {
            id,
            started: now,
            last: now,
            slow: Vec::new(),
        }
    }

    fn done(&mut self, step: &str) {
        let took = self.last.elapsed().as_secs_f64();
        if took >= 0.2 {
            self.slow.push(format!("{step} {took:.1} s"));
        }
        self.last = Instant::now();
    }
}

impl Drop for PollSteps {
    fn drop(&mut self) {
        let took = self.started.elapsed().as_secs_f64();
        if took >= 1.0 {
            let steps = self.slow.join(", ");
            tracing::info!("vlc: a poll for #{} took {took:.1} s: {steps}", self.id);
        }
    }
}

/// `GET /vlc/{id}/open.m3u` — a tiny playlist file (Content-Disposition
/// attachment) pointing at `/vlc/{id}/stream`. The browser downloads it and the
/// OS hands it to VLC → VLC plays the raw source. Emitted for ANY valid result
/// (the /stream endpoint handles all download states), so VLC works for
/// fresh/partial/complete sources alike.
/// `GET /vlc/{id}/ready` — is this source ready to open in VLC without hanging?
/// The web remote polls this after a VLC play, shows download progress, and only
/// fires the `vlc://` launch once ready — so the user never quits+re-clicks after a
/// fresh 4K torrent buffers (2026-08-03). Ready when: (a) a complete on-disk file
/// exists (static serve, instant), or (b) the torrent is fully downloaded, or (c) a
/// healthy head-start buffer is present — the prefetch (fired here) primes the
/// head+tail Cues, while a verified opening prefix or measured healthy-delivery
/// cushion gates launch. No whole-file percentage threshold is used. See
/// docs/PLAYBACK_READINESS.md for thresholds, tradeoffs and remaining limits.
async fn handle_vlc_ready(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<usize>,
    axum::extract::Query(pin): axum::extract::Query<VlcPinQuery>,
) -> Json<Value> {
    let mut steps = PollSteps::new(id);
    // Take the copy FIRST, before anything resolves an id. The readiness poll is
    // the first thing every VLC play does, so `last_search` still holds the
    // release here; from the next call on, every lookup below reads the pinned
    // list instead and no later search can repoint this play.
    pin_vlc_search(&state, VlcPin::from_query(&pin));
    let id = remap_id_by_infohash(&state, id, VlcPin::from_query(&pin));
    // COMPLETE file on disk → instantly ready (served static + fully seekable).
    //
    // "Complete" has to be PROVEN, not assumed from a resolver returning Some. The
    // lenient resolver deliberately passes a sparse >=100MB partial — this project's own
    // notes say so and warn against gating on it — so this short-circuit was declaring
    // "on disk, 100%, ready" over a half-downloaded file, and VLC then opened something
    // with no tail and stalled. Star City S01E01, 2026-08-27: 845MB of a 9.6GB release
    // reported ready:true. is_physically_full is the same gate the resume start-time
    // already uses, for exactly this reason.
    let complete = resolve_local_file_for_result(&state, id, VlcPin::from_query(&pin))
        .into_iter()
        .chain(resolve_local_file_lenient(
            &state,
            id,
            VlcPin::from_query(&pin),
        ))
        .find(|(path, _)| is_physically_full(path, 0));
    let probed = cached_media_quality(&state, id, VlcPin::from_query(&pin));
    steps.done("looking on disk");
    if let Some((path, _)) = &complete {
        // The bytes, before "ready": a complete file on disk is the one case where
        // this poll says yes at once, so the probe runs inline here (once, cached).
        // VisionQuest S01E06 was complete, named `DV.HDR`, and profile 5 (2026-11-09).
        let probed = media_quality_now(&state, path).await;
        if probed
            .as_ref()
            .is_some_and(|q| q.dolby_vision_without_fallback())
        {
            record_dolby_vision_p5(&state, id, VlcPin::from_query(&pin), path);
            return dolby_vision_p5_refusal();
        }
        // Warm the external English subtitle before VLC asks for it. On a complete
        // file this is the SLOW case (alass aligns over the whole file, 38.9s measured
        // on Star City S01E06) and VLC blocks on its `--input-slave`, so doing it here
        // — during the poll the SPA already runs — is what keeps the open instant.
        spawn_vlc_subtitle_warm(&state, id, VlcPin::from_query(&pin));
        return Json(json!({
            "ready": true, "pct": 100, "phase": "on disk", "quality": probed,
        }));
    }
    spawn_vlc_subtitle_warm(&state, id, VlcPin::from_query(&pin));
    // Safe on a partial torrent: a sparse file reports its full logical size and
    // the duration sits in the container header, so the probe describes the
    // finished encode from the first moments of the download.
    spawn_media_probe(&state, id, VlcPin::from_query(&pin));
    // The same adoption the serve does, so readiness and the serve cannot disagree
    // about which torrent is behind this result. They are separate code paths, and
    // when they diverge the failure surfaces as VLC's own "unable to open the MRL".
    let adopted = adopt_owning_torrent(&state, id, VlcPin::from_query(&pin)).await;
    steps.done("finding its torrent");
    let (magnet, file_index) = match &adopted {
        Some((_, idx)) => (String::new(), *idx),
        None => {
            let Some((magnet, file_index, _, _, _)) =
                resolve_result_for_vlc(&state, id, VlcPin::from_query(&pin))
            else {
                return Json(
                    json!({ "ready": false, "error": "Result not found — search again." }),
                );
            };
            if magnet.is_empty() {
                return Json(json!({ "ready": false, "error": "No magnet for this source." }));
            }
            (magnet, file_index)
        }
    };
    // Ensure the torrent is running + its head/tail (Cues) are being prioritized.
    let tid = match &adopted {
        Some((tid, _)) => *tid,
        None => match begin_or_poll_start(&state, &magnet, file_index) {
            StartState::Ready(tid) => tid,
            // Being found right now. Say so and let the next poll ask again — the
            // request must never sit on this, which is what froze the screen and made
            // Cancel inert.
            StartState::InFlight => {
                let waited = lock_recover(&state.starts)
                    .get(&magnet)
                    .map(|(_, at)| at.elapsed())
                    .unwrap_or_default();
                let pin = VlcPin::from_query(&pin);
                if let Some(winner) = rival_that_opens_first(&state, id, pin, 0, waited).await {
                    return better_source(winner);
                }
                return Json(json!({
                    "ready": false, "pct": 0, "open_pct": 0,
                    "phase": "finding the source", "quality": probed,
                }));
            }
            // A magnet whose swarm has no reachable peers never resolves its
            // metadata, so this used to hang forever and the readiness poll simply
            // stopped answering. Report it as DEAD and distinctly, so the caller can
            // rotate to the next ranked source — exactly what handle_play's auto-retry
            // loop already does on the Chromecast path. The VLC path had no
            // equivalent, and the ▶ button always picks result #1, so one dead top
            // pick meant a spinner that never resolved (The Diplomat S03E01,
            // 2026-08-27).
            StartState::Failed(e) => {
                let dead = e.contains(crate::torrent_engine::NO_PEERS_ERROR);
                let pin = VlcPin::from_query(&pin);
                if dead && a_rival_delivers(&state, id, pin) {
                    if let Some(winner) =
                        rival_that_opens_first(&state, id, pin, 0, RIVAL_AFTER).await
                    {
                        return better_source(winner);
                    }
                    return Json(json!({
                        "ready": false, "pct": 0, "open_pct": 0,
                        "phase": "another source is on its way", "quality": probed,
                    }));
                }
                tracing::warn!("VLC: torrent start failed for #{}: {}", id, e);
                return Json(json!({
                    "ready": false, "pct": 0, "dead": dead,
                    "error": if dead { None } else { Some(format!("Couldn't start torrent: {}", e)) },
                    "phase": if dead { "no seeds" } else { "couldn't start" },
                }));
            }
        },
    };
    // Do NOT reap here. /vlc/ready is POLLED (~1s) and can run CONCURRENTLY for
    // several tapped sources; a reap keyed to THIS poll's tid stops the OTHER sources'
    // in-flight torrents, whose own polls then restart them — a mutual start↔stop
    // death spiral where nothing ever buffers (2026-08-05 regression from the FD-leak
    // reap). Supersession is committed at the /stream serve (the source VLC actually
    // opens, handle_vlc_stream); the SPA also polls only one source at a time.
    // One lasting reader marks the head and tail as urgent, so that other peers help with a
    // late piece of them. The bounded reads below only measure what has arrived, and later
    // polls find the task running and add nothing.
    state
        .torrent_engine
        .hold_opening(tid, file_index.unwrap_or(0) as usize);
    let (bytes, fetched, total, finished, peers, speed, initializing) = state
        .torrent_engine
        .progress(tid)
        .map(|p| {
            (
                p.bytes_downloaded,
                p.bytes_fetched,
                p.bytes_total,
                p.finished
                    && state
                        .torrent_engine
                        .file_is_selected(tid, file_index.unwrap_or(0) as usize),
                p.peers_connected,
                p.speed_bps,
                p.state == crate::torrent_engine::TorrentState::Initializing,
            )
        })
        .unwrap_or((0, 0, 0, false, 0, 0, false));

    // STALL GATE — the VLC twin of do_play's `check_torrent_progress`.
    //
    // A source can resolve its metadata (so it is not "dead" in the no-peers sense) and
    // then deliver nothing at all. Without a gate the remote polled such a source for its
    // full 15-minute ceiling, which is indistinguishable from a hang.
    //
    // The condition is deliberately bytes AND peers AND speed all zero, copied from
    // check_torrent_progress rather than re-derived. Day-one swarm poisoning fills
    // connection slots with decoys that handshake but send nothing, so a poisoned source
    // sits at 0 bytes for ~30s and then flows (measured, HotD S03E04) — it has PEERS
    // throughout, so it survives this gate and gets its breakthrough. Gating on bytes
    // alone would kill exactly the sources f30fdca taught us to wait for.
    //
    // Both gates count bytes DELIVERED since the first poll (mark_vlc_first_poll): a
    // torrent resumed from disk starts with bytes > 0 and used to pass as alive forever.
    // A torrent with nothing on disk is judged here, at once, as before. One resumed from
    // disk is judged after the readiness check below, so an opening already on disk
    // still plays instead of being thrown away.
    let (first, delivered) = {
        let mut m = lock_recover(&state.vlc_first_poll);
        mark_vlc_first_poll(&mut m, tid, bytes, initializing, Instant::now())
    };
    let elapsed = first.elapsed().as_secs();
    let gate_secs = vlc_stall_gate_secs(total);
    // A silent source is not given up while an equal beside it delivers: the wait goes on until
    // one of them opens.
    let no_delivery = vlc_source_is_stalled(delivered, peers, speed, elapsed, total, initializing)
        && !a_rival_delivers(&state, id, VlcPin::from_query(&pin));
    // The race below holds this answer for up to `race_timeout_secs`. Where equals are already
    // running beside the pick it would only hide them: one had its whole opening here for 20 s
    // while the page waited for the race (Shōgun, 2026-12-30).
    let race_due = !finished
        && !initializing
        && race_switch_is_warranted(delivered, peers, speed, elapsed)
        && !has_rivals(&state, id, VlcPin::from_query(&pin));
    let judge_now = bytes == 0;
    if judge_now && no_delivery {
        tracing::warn!(
            "vlc: torrent {} has no bytes, peers or speed after {}s — treating source as dead",
            tid,
            gate_secs
        );
        return Json(json!({
            "ready": false, "pct": 0, "dead": true, "phase": "no seeds",
        }));
    }

    // Race the top candidates once the pick has been given a fair chance and is
    // delivering NOTHING. Runs at most once per source; the winner is returned as a
    // switch so the remote can move to it using the same rotation plumbing.
    if judge_now && race_due {
        if let Some(winner) = maybe_race_sources_for_vlc(&state, id, VlcPin::from_query(&pin)).await
        {
            if winner != id {
                return Json(json!({
                    "ready": false, "pct": 0, "switch_to": winner, "phase": "better source found",
                }));
            }
        }
    }
    let frac = if total > 0 {
        bytes as f64 / total as f64
    } else {
        0.0
    };
    // Readiness is about contiguous playable bytes and the container index,
    // not a percentage of the whole movie. A large encode must not wait for
    // 15% (often >1 GiB) when its verified opening cushion is already present.
    let ends_ok = if finished || bytes > 0 {
        finished
            || state
                .torrent_engine
                .ends_present(tid, file_index.unwrap_or(0) as usize)
    } else {
        false
    };
    steps.done("the file's ends");
    let (opening_bytes, opening_target) = if finished {
        (1, 1)
    } else {
        state
            .torrent_engine
            .startup_buffer(tid, file_index.unwrap_or(0) as usize)
    };
    steps.done("reading the opening");
    let opening_ok = opening_target > 0 && opening_bytes >= opening_target;
    // Asked of the torrent's own file. The lookup by release name above passes a partial file
    // only from 100 MB on, so until 2026-12-30 the bitrate was unknown for the whole opening
    // and the early ways to open never applied.
    let file_path = state
        .torrent_engine
        .file_relative_path(tid, file_index.unwrap_or(0) as usize)
        .map(|rel| resolve_media_dir(&state).join(rel));
    let probed = match (&file_path, probed) {
        (Some(p), None) if bytes > 0 => media_quality_now(&state, p).await,
        (_, known) => known,
    };
    steps.done("the bitrate");
    let bitrate = probed.as_ref().map(|q| q.bitrate_bps).unwrap_or(0);
    let (stalled, early) = {
        let now = Instant::now();
        let mut progress = lock_recover(&state.vlc_buffer_progress);
        progress.retain(|_, p| now.duration_since(p.polled_at).as_secs() < 600);
        let sample = progress
            .entry((tid, file_index.unwrap_or(0)))
            .or_insert_with(|| BufferProgress::new(opening_bytes, bytes, now));
        let stalled = sample.stalled(opening_bytes, bytes, initializing, now);
        if !initializing {
            sample.record_arrival(fetched, now);
        }
        let early = !initializing && sample.early_opening(opening_bytes, bitrate, now);
        if !finished && !initializing && sample.worth_logging(opening_bytes, ends_ok) {
            tracing::info!(
                "vlc opening: torrent {tid} after {elapsed}s has {:.0} of {:.0} MiB in a row from the start, end of file {}, {:.0} MiB in all, {peers} peers, {:.0} Mbit/s",
                opening_bytes as f64 / 1048576.0,
                opening_target as f64 / 1048576.0,
                if ends_ok { "here" } else { "missing" },
                bytes as f64 / 1048576.0,
                speed as f64 * 8.0 / 1e6
            );
        }
        (stalled, early)
    };
    // The container ends must be here whichever way the opening counts as enough; claimed
    // seed counts never do.
    let ready = vlc_opening_ready(finished, ends_ok, opening_ok, early);
    // The resumed-from-disk half of the two gates above: same verdicts, applied only
    // when what is on disk cannot open the episode.
    if !judge_now && !ready {
        if race_due {
            if let Some(winner) =
                maybe_race_sources_for_vlc(&state, id, VlcPin::from_query(&pin)).await
            {
                if winner != id {
                    return Json(json!({
                        "ready": false, "pct": 0, "switch_to": winner, "phase": "better source found",
                    }));
                }
            }
        }
        if no_delivery {
            tracing::warn!(
                "vlc: resumed torrent {} received nothing and has no peers after {}s, and its opening is not on disk — treating source as dead",
                tid,
                gate_secs
            );
            return Json(json!({
                "ready": false, "pct": 0, "dead": true, "phase": "no seeds",
            }));
        }
    }
    if !ready && !initializing && stalled {
        return Json(json!({"ready": false, "dead": true,
            "phase": "source stopped delivering", "pct": (frac * 100.0) as u32}));
    }
    // A slow first piece says nothing about the other releases, so an equally good one is
    // started beside this one and the wait moves to whichever opens first.
    if ready {
        drop_rival(&state, id, VlcPin::from_query(&pin));
    } else if !initializing {
        let (pin, waited) = (VlcPin::from_query(&pin), first.elapsed());
        let winner = rival_that_opens_first(&state, id, pin, opening_bytes, waited).await;
        steps.done("the sources beside it");
        if let Some(winner) = winner {
            return better_source(winner);
        }
    }
    let open_pct = opening_progress_pct(opening_bytes, opening_target, ends_ok, ready);
    let wait_reason = if ready {
        None
    } else if !opening_ok {
        Some("Filling the opening buffer")
    } else if !ends_ok {
        Some("Waiting for the video seek index")
    } else {
        Some("Preparing playback")
    };
    // RUNWAY, not percent. Percent-downloaded is the number that told Fredrik "32%" while
    // he had seven minutes of watchable video, and playback stalled exactly at the seven.
    // The contiguous run from the playhead is what he can actually act on.
    // Runway needs a DURATION to be expressed in minutes, and while a stream is still
    // buffering nothing is playing yet so `live_position` has none. The file itself does,
    // once its beginning is here (`probe_duration` asks for no earlier, or this poll would
    // wait minutes for ffprobe). Cached per torrent, since it never changes.
    //
    // Every guard is read into a plain value and DROPPED before the await: holding a
    // std::sync MutexGuard across an await makes the future non-Send, which axum rejects
    // at compile time with a Handler trait error that names nothing useful.
    let cached_dur = { lock_recover(&state.media_dur).get(&tid).copied() };
    let dur = match cached_dur {
        Some(d) => Some(d),
        None => match (&file_path, bytes > 0) {
            (Some(p), true) => {
                let probed = crate::transcode::probe_duration(p).await;
                if let Some(d) = probed {
                    lock_recover(&state.media_dur).insert(tid, d);
                }
                probed
            }
            _ => None,
        },
    };
    // Partial files currently start at zero; a prior VLC session's playhead must
    // not describe this new source's opening buffer.
    let runway = dur.filter(|d| *d > 0.0).and_then(|d| {
        file_path.as_ref().and_then(|p| {
            let file_size = std::fs::metadata(p).ok()?.len();
            disk::runway_secs(p.as_path(), 0, file_size, d)
        })
    });
    // The bytes decide what the name could not: the container header is on disk
    // once the file is openable (and often long before), and it carries the Dolby
    // Vision record. Inline only at the moment of saying "ready", so a poll never
    // waits on ffprobe before that; until then the background probe fills the cache.
    let quality = match &file_path {
        Some(p) if ready => media_quality_now(&state, p).await,
        p => cached_media_quality_at(&state, p.as_deref()),
    };
    if let (Some(p), true) = (
        &file_path,
        quality
            .as_ref()
            .is_some_and(|q| q.dolby_vision_without_fallback()),
    ) {
        record_dolby_vision_p5(&state, id, VlcPin::from_query(&pin), p);
        return dolby_vision_p5_refusal();
    }
    Json(json!({
        "ready": ready,
        "wait_reason": wait_reason,
        "pct": (frac * 100.0) as u32,
        // Progress toward being OPENABLE. `pct` stays as the raw
        // fraction-of-file for anything that wants it, but this is the honest
        // one to draw a waiting bar with.
        "open_pct": open_pct,
        "bytes": bytes,
        "total": total,
        // Liveness and swarm health, for the panel to show without words: motion
        // maps to speed, and a dot per peer says whether anyone is feeding it.
        // Both were computed here already and simply never left the server.
        "speed_bps": speed,
        "peers": peers,
        // Playtime CLEARED, and the episode's length to measure it against. This is
        // the honest unit for a waiting bar: bytes-downloaded answers a question
        // nobody asked, while "how many minutes can I watch" is the actual one.
        "runway_secs": runway,
        "dur_secs": dur,
        "quality": quality,
        "phase": if finished { "complete" } else if ready { "buffered" } else { "buffering" },
    }))
}

/// `GET /library/vlc.m3u?title=<raw_name>` — the library counterpart of
/// `/vlc/{id}/open.m3u`. Resolves the library file to its serve-library URL and
/// returns a one-entry .m3u VLC opens directly (native decode on the Mac, no the server
/// GPU). The SPA's library play routes here for the `vlc` target, sharing the same
/// device-targeting dispatch as a torrent play.
/// `GET /library/files?title=` — proxy to the serve-library origin's file list for
/// ONE directory release, so the SPA talks to a single host. Feeds the pack chooser:
/// a library card whose `file_count` > 1 fetches this, shows the episodes, and plays
/// the chosen one via `/library/vlc.m3u?title=&file=`. 2026-08-26.
async fn handle_library_files(
    State(state): State<SharedState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let title = params.get("title").map(|s| s.as_str()).unwrap_or("");
    if title.is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": "title required"})),
        )
            .into_response();
    }
    let client = reqwest::Client::new();
    for origin in &state.config.remote_origins {
        let base = origin.trim_end_matches('/');
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(25),
            client
                .get(format!("{}/library/files", base))
                .query(&[("title", title)])
                .send(),
        )
        .await;
        if let Ok(Ok(r)) = resp {
            if r.status().is_success() {
                if let Ok(v) = r.json::<serde_json::Value>().await {
                    return Json(v).into_response();
                }
            }
        }
    }
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({"error": "library origin unreachable or no such release"})),
    )
        .into_response()
}

async fn handle_vlc_library_playlist(
    State(state): State<SharedState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let title = params.get("title").map(|s| s.as_str()).unwrap_or("");
    if title.is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": "title required"})),
        )
            .into_response();
    }
    // `file` = the exact inner filename chosen from the pack chooser; absent for a
    // single-file release, in which case the origin runs its title matcher.
    let file = params
        .get("file")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty());
    match resolve_library_vlc_url(&state, title, file).await {
        Some(url) => {
            let label = file.unwrap_or(title);
            // PARITY WITH THE TORRENT .m3u (2026-08-28). This playlist carried NO
            // EXTVLCOPT at all, so a library play got neither the "never a dub"
            // audio-language preference nor the jitter buffer that the torrent path has
            // had since the auhal work — the two VLC entry points behaved differently
            // for no reason anyone chose.
            //
            // Best-effort: the language lookup is a TMDB round-trip on a user-initiated
            // play, and any failure simply omits the option and leaves VLC's own default.
            let lang_opt = {
                let clean = crate::search::clean_title_for_tmdb(label);
                let meta = state
                    .search_engine
                    .title_meta(&clean, false, true, None, None, None)
                    .await;
                meta.get("original_language")
                    .and_then(|v| v.as_str())
                    .map(|o| format!("#EXTVLCOPT:audio-language={}\n", vlc_audio_lang_pref(o)))
                    .unwrap_or_default()
            };
            let body = format!(
                "#EXTM3U\n#EXTINF:-1,{}\n{}#EXTVLCOPT:network-caching=3000\n{}\n",
                label, lang_opt, url
            );
            (
                [(axum::http::header::CONTENT_TYPE, "audio/x-mpegurl")],
                body,
            )
                .into_response()
        }
        None => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "Library file not found, or its origin is offline."})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Podcasts and audiobooks (2026-11-04). See src/podcast.rs and src/audiobook.rs.
// ---------------------------------------------------------------------------

// Upstream failures answer 424, not 502/503: the web remote reads those two as "spela
// itself is down" and would replace the reason with a generic message.
fn bad_request(msg: &str) -> axum::response::Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({ "error": msg })),
    )
        .into_response()
}

fn not_found(msg: &str) -> axum::response::Response {
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({ "error": msg })),
    )
        .into_response()
}

fn m3u_response(body: String) -> axum::response::Response {
    (
        [(axum::http::header::CONTENT_TYPE, "audio/x-mpegurl")],
        body,
    )
        .into_response()
}

/// The address a player on the LAN uses to reach this server: `stream_host` when it is
/// configured (the server), else the Host the request arrived on, which the Host allowlist
/// has already approved.
fn lan_base(state: &ServerState, headers: &HeaderMap) -> String {
    if !state.config.stream_host.is_empty() {
        return format!("http://{}:{}", state.config.stream_host, state.config.port);
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1");
    format!("http://{host}")
}

/// The Chromecast that the last podcast or audiobook was cast to, for `/audio/control`.
/// Audio casts create no `CurrentStream`, so the video controls cannot find it.
static AUDIO_CAST_DEVICE: once_cell::sync::Lazy<Mutex<Option<String>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(None));

fn chromecast_audio_type(t: &str, url: &str) -> String {
    let t = t.trim().to_ascii_lowercase();
    match t.as_str() {
        "audio/x-m4a" | "audio/m4a" | "audio/x-m4b" | "audio/m4b" => "audio/mp4".into(),
        "audio/mp3" | "audio/x-mp3" | "audio/x-mpeg" => "audio/mpeg".into(),
        "" => crate::podcast::audio_type_from_url(url).into(),
        _ => t,
    }
}

async fn cast_audio(
    state: &SharedState,
    device: String,
    url: String,
    content_type: String,
    duration: Option<f64>,
    meta: cast::CastMetadata,
) -> axum::response::Response {
    if device.is_empty() {
        return bad_request("cast_name required (no default Chromecast is set)");
    }
    let st = state.clone();
    let dev = device.clone();
    let out = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&st.cast);
        cast.cast_url(&dev, &url, &content_type, duration, None, &meta)
    })
    .await;
    match out {
        Ok(Ok(r)) => {
            *lock_recover(&AUDIO_CAST_DEVICE) = Some(device);
            Json(json!({ "status": r.status, "device": r.device })).into_response()
        }
        Ok(Err(e)) => (
            axum::http::StatusCode::FAILED_DEPENDENCY,
            Json(json!({ "error": format!("Cast failed: {e}") })),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Cast task failed: {e}") })),
        )
            .into_response(),
    }
}

/// `GET /podcast/search?q=` — shows from Apple's podcast directory.
async fn handle_podcast_search(
    State(state): State<SharedState>,
    axum::extract::Query(p): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let q = p.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return bad_request("q required");
    }
    let country = p
        .get("country")
        .filter(|c| c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic()))
        .cloned()
        .unwrap_or_else(|| state.config.podcast_country.clone());
    match crate::podcast::search(q, &country).await {
        Ok(shows) => Json(json!({ "query": q, "shows": shows })).into_response(),
        Err(e) => (
            axum::http::StatusCode::FAILED_DEPENDENCY,
            Json(json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// `GET /podcast/episodes?id=&offset=&limit=` — a show's episodes, newest first.
async fn handle_podcast_episodes(
    axum::extract::Query(p): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let Some(id) = p.get("id").and_then(|s| s.parse::<u64>().ok()) else {
        return bad_request("id required");
    };
    let offset = p
        .get("offset")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = p
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .min(500);
    match crate::podcast::feed(id).await {
        Ok(f) => {
            let total = f.episodes.len();
            let page: Vec<_> = f.episodes.into_iter().skip(offset).take(limit).collect();
            Json(json!({
                "id": id, "title": f.title, "author": f.author, "artwork": f.artwork,
                "total": total, "offset": offset, "episodes": page,
            }))
            .into_response()
        }
        Err(e) => (
            axum::http::StatusCode::FAILED_DEPENDENCY,
            Json(json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// `GET /podcast/vlc.m3u?id=&ep=&t=` — a one-episode VLC playlist; `t` resumes.
async fn handle_podcast_playlist(
    axum::extract::Query(p): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let (Some(id), Some(guid)) = (p.get("id").and_then(|s| s.parse::<u64>().ok()), p.get("ep"))
    else {
        return bad_request("id and ep required");
    };
    let start = p
        .get("t")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|t| t as u64);
    match crate::podcast::episode(id, guid).await {
        Ok((f, ep)) => m3u_response(crate::podcast::vlc_playlist(&f.title, &ep, start)),
        Err(e) => not_found(&format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct PodcastCastReq {
    id: u64,
    ep: String,
    cast_name: Option<String>,
}

/// `POST /podcast/cast {id, ep, cast_name}` — the episode's audio on a Chromecast. The
/// URL is taken from the feed here, never from the client.
async fn handle_podcast_cast(
    State(state): State<SharedState>,
    Json(req): Json<PodcastCastReq>,
) -> axum::response::Response {
    let (f, ep) = match crate::podcast::episode(req.id, &req.ep).await {
        Ok(x) => x,
        Err(e) => return not_found(&format!("{e:#}")),
    };
    let device = req
        .cast_name
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| state.config.default_device.clone());
    let meta = cast::CastMetadata {
        title: Some(ep.title.clone()),
        series_title: Some(f.title.clone()),
        poster_url: f.artwork.clone(),
        ..Default::default()
    };
    let ctype = chromecast_audio_type(&ep.audio_type, &ep.audio_url);
    cast_audio(
        &state,
        device,
        ep.audio_url,
        ctype,
        ep.duration_s.map(|d| d as f64),
        meta,
    )
    .await
}

/// `GET /audiobook/search?q=` — books from the Pirate Bay, Knaben and AudioBook Bay.
async fn handle_audiobook_search(
    axum::extract::Query(p): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let q = p.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return bad_request("q required");
    }
    let r = crate::audiobook::search(q).await;
    Json(json!({ "query": q, "books": r.books, "failed_sources": r.failed })).into_response()
}

#[derive(Deserialize)]
struct AudiobookStartReq {
    hash: String,
    name: String,
}

/// `POST /audiobook/start {hash, name}` — add the book's torrent (every file) and answer
/// with the torrent id. Goes through `start_torrent_for_play`, so the media cap applies.
async fn handle_audiobook_start(
    State(state): State<SharedState>,
    Json(req): Json<AudiobookStartReq>,
) -> axum::response::Response {
    let Some(hash) = crate::audiobook::valid_hash(&req.hash) else {
        return bad_request("hash must be a 40-character hex info hash");
    };
    let name = crate::podcast::one_line(req.name.trim());
    let magnet = crate::audiobook::magnet(&hash, &name);
    match start_torrent_for_play(&state, &magnet, None).await {
        Ok((id, _)) => {
            crate::audiobook::register(&hash, &name);
            Json(json!({ "id": id, "name": name })).into_response()
        }
        Err(e) => (
            axum::http::StatusCode::FAILED_DEPENDENCY,
            Json(json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// `GET /audiobook/{id}/files` — chapters in listening order once the torrent's metadata
/// has arrived (`ready: false` until then), plus download progress.
async fn handle_audiobook_files(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<u32>,
) -> axum::response::Response {
    let Some(name) = crate::audiobook::name_of(&state.torrent_engine, id) else {
        return not_found("No audiobook with that id on this server");
    };
    let progress = state.torrent_engine.progress(id).map(|p| {
        json!({ "downloaded": p.bytes_downloaded, "total": p.bytes_total,
                "peers": p.peers_connected, "speed_bps": p.speed_bps, "finished": p.finished })
    });
    match state.torrent_engine.file_list(id) {
        None => Json(json!({ "id": id, "name": name, "ready": false, "progress": progress }))
            .into_response(),
        Some(all) => {
            let files: Vec<_> = crate::audiobook::listening_order(all)
                .into_iter()
                .map(|(idx, path, len)| {
                    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
                    json!({ "idx": idx, "label": crate::audiobook::chapter_label(&path), "ext": ext, "bytes": len })
                })
                .collect();
            Json(json!({ "id": id, "name": name, "ready": true, "files": files, "progress": progress })).into_response()
        }
    }
}

/// `GET /audiobook/{id}/open.m3u` — every chapter, in order, for VLC.
async fn handle_audiobook_playlist(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<u32>,
    headers: HeaderMap,
) -> axum::response::Response {
    let Some(name) = crate::audiobook::name_of(&state.torrent_engine, id) else {
        return not_found("No audiobook with that id on this server");
    };
    let Some(all) = state.torrent_engine.file_list(id) else {
        return (
            axum::http::StatusCode::CONFLICT,
            Json(json!({ "error": "Still fetching the torrent's file list" })),
        )
            .into_response();
    };
    let files = crate::audiobook::listening_order(all);
    match crate::audiobook::vlc_playlist(&lan_base(&state, &headers), id, &name, &files) {
        Ok(m) => m3u_response(m),
        Err(e) => not_found(&format!("{e:#}")),
    }
}

/// `GET /audiobook/{id}/file/{idx}` — one chapter, Range-served from the torrent as it
/// downloads. Open to the LAN (VLC, a Chromecast, a phone), unlike `/torrent/*`, but only
/// for torrents started as audiobooks and only for their audio files.
async fn handle_audiobook_file(
    State(state): State<SharedState>,
    axum::extract::Path((id, idx)): axum::extract::Path<(u32, usize)>,
    headers: HeaderMap,
) -> axum::response::Response {
    if crate::audiobook::name_of(&state.torrent_engine, id).is_none() {
        return not_found("No audiobook with that id on this server");
    }
    let is_audio = state
        .torrent_engine
        .file_list(id)
        .and_then(|f| f.into_iter().find(|(i, _, _)| *i == idx))
        .is_some_and(|(_, p, _)| crate::audiobook::is_audio(&p));
    if !is_audio {
        return not_found("No audio file with that index in this book");
    }
    if let Err(e) = state.torrent_engine.resume_for(id, idx).await {
        tracing::debug!("audiobook: resume_for({id}, {idx}) failed: {e}");
    }
    let path = state
        .torrent_engine
        .file_list(id)
        .and_then(|f| f.into_iter().find(|(i, _, _)| *i == idx))
        .map(|(_, p, _)| p)
        .unwrap_or_default();
    match crate::torrent_stream::serve_torrent_stream(&state.torrent_engine, id, idx, &headers)
        .await
    {
        Ok(mut r) => {
            // The shared stream handler labels everything as Matroska video; a phone's
            // <audio> element refuses that, so say what the chapter is.
            if let Ok(v) =
                axum::http::HeaderValue::from_str(crate::podcast::audio_type_from_url(&path))
            {
                r.headers_mut().insert(axum::http::header::CONTENT_TYPE, v);
            }
            r
        }
        Err(code) => (code, "stream unavailable").into_response(),
    }
}

#[derive(Deserialize)]
struct AudiobookCastReq {
    file: usize,
    cast_name: Option<String>,
}

/// `POST /audiobook/{id}/cast {file, cast_name}` — one chapter on a Chromecast.
async fn handle_audiobook_cast(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<u32>,
    headers: HeaderMap,
    Json(req): Json<AudiobookCastReq>,
) -> axum::response::Response {
    let Some(name) = crate::audiobook::name_of(&state.torrent_engine, id) else {
        return not_found("No audiobook with that id on this server");
    };
    let Some(path) = state
        .torrent_engine
        .file_list(id)
        .and_then(|f| f.into_iter().find(|(i, _, _)| *i == req.file))
        .map(|(_, p, _)| p)
        .filter(|p| crate::audiobook::is_audio(p))
    else {
        return not_found("No audio file with that index in this book");
    };
    let url = format!(
        "{}/audiobook/{id}/file/{}",
        lan_base(&state, &headers),
        req.file
    );
    let device = req
        .cast_name
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| state.config.default_device.clone());
    let meta = cast::CastMetadata {
        title: Some(crate::audiobook::chapter_label(&path)),
        series_title: Some(name),
        ..Default::default()
    };
    let ctype = chromecast_audio_type("", &path);
    cast_audio(&state, device, url, ctype, None, meta).await
}

#[derive(Deserialize)]
struct AudiobookRemoveReq {
    hash: String,
}

/// `POST /audiobook/remove {hash}` — stop a book's torrent and delete its files on this
/// server. Only books started as audiobooks; any other torrent is refused. Used when the
/// listener has finished the book (`spela audiobook finished --remove`).
async fn handle_audiobook_remove(
    State(state): State<SharedState>,
    Json(req): Json<AudiobookRemoveReq>,
) -> axum::response::Response {
    let Some(hash) = crate::audiobook::valid_hash(&req.hash) else {
        return bad_request("hash must be a 40-character hex info hash");
    };
    let Some(name) = crate::audiobook::name_for_hash(&hash) else {
        return not_found("That torrent was not started as an audiobook here");
    };
    if let Some(id) = state.torrent_engine.id_for_hash(&hash) {
        if let Err(e) = state.torrent_engine.stop(id, true).await {
            return (
                axum::http::StatusCode::FAILED_DEPENDENCY,
                Json(json!({ "error": format!("Could not remove the torrent: {e}") })),
            )
                .into_response();
        }
    }
    crate::audiobook::forget(&hash);
    Json(json!({ "removed": name, "hash": hash })).into_response()
}

#[derive(Deserialize)]
struct AudioControlReq {
    cmd: String,
    seconds: Option<f64>,
}

/// `POST /audio/control {cmd: pause|resume|stop|seek, seconds}` — the Chromecast that the
/// last podcast or audiobook went to.
async fn handle_audio_control(
    State(state): State<SharedState>,
    Json(req): Json<AudioControlReq>,
) -> axum::response::Response {
    let Some(device) = lock_recover(&AUDIO_CAST_DEVICE).clone() else {
        return not_found("Nothing has been cast as audio yet");
    };
    let st = state.clone();
    let dev = device.clone();
    let cmd = req.cmd.clone();
    let out = tokio::task::spawn_blocking(move || {
        let mut cast = lock_recover(&st.cast);
        match cmd.as_str() {
            "pause" => cast.pause(&dev),
            "resume" => cast.resume(&dev),
            "stop" => cast.stop_cast(&dev),
            "seek" => cast.seek(&dev, req.seconds.unwrap_or(0.0).max(0.0)),
            other => Err(anyhow::anyhow!("unknown command {other}")),
        }
    })
    .await;
    match out {
        Ok(Ok(r)) => {
            if req.cmd == "stop" {
                *lock_recover(&AUDIO_CAST_DEVICE) = None;
            }
            Json(json!({ "status": r.status, "device": device })).into_response()
        }
        Ok(Err(e)) => (
            axum::http::StatusCode::FAILED_DEPENDENCY,
            Json(json!({ "error": format!("{e}") })),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("{e}") })),
        )
            .into_response(),
    }
}

/// How long a "no English subtitle exists for this episode" answer is trusted.
/// Short on purpose: OpenSubtitles gains files for a just-aired episode over the
/// following days, so a re-play tomorrow must look again.
const SUB_MISSING_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long the start of a film waits for a subtitle that is still being fetched.
const VLC_SUB_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

/// 2026-09-05: cache key for one title's external English subtitle. Keyed by
/// IMDb id + `sNNeMM`, because `fetch_subtitles` writes to a single shared
/// `subtitle_<lang>.srt` in media_dir — one path for every title on the box, so
/// two episodes fetched in succession overwrite each other's file.
fn vlc_sub_cache_key(imdb: &str, season: Option<u32>, episode: Option<u32>) -> String {
    match (season, episode) {
        (Some(s), Some(e)) => format!("{imdb}_s{s:02}e{e:02}_eng"),
        _ => format!("{imdb}_eng"),
    }
}

fn vlc_sub_cache_path(media_dir: &std::path::Path, key: &str) -> std::path::PathBuf {
    media_dir.join("subs").join(format!("{key}.srt"))
}

/// Resolve the external English subtitle for a VLC-path result, using an on-disk
/// per-episode cache. Returns the cached path, or `None` when no English subtitle
/// exists anywhere for this title.
///
/// Why a cache at all: with the subtitle now passed to VLC as `--input-slave`
/// (see the handler script), VLC BLOCKS on fetching it while opening the item.
/// A cold fetch against a fully-downloaded release runs alass alignment over the
/// whole file and measured 38.9s on Star City S01E06 — far past anything VLC
/// will wait through. `/vlc/{id}/ready` warms this in the background during the
/// seconds the SPA is already polling, so by the time VLC launches it is a
/// local file read.
async fn ensure_vlc_subtitle(
    state: &SharedState,
    id: usize,
    pin: VlcPin<'_>,
) -> Option<std::path::PathBuf> {
    let search = vlc_search(state, pin);
    let imdb = search
        .as_ref()
        .and_then(|s| s.show.as_ref())
        .and_then(|sh| sh.imdb_id.clone())
        .filter(|i| !i.is_empty())?;
    let (season, episode) = match search.as_ref().and_then(|s| s.searching.as_ref()) {
        Some(e) => (Some(e.season), Some(e.episode)),
        None => (None, None),
    };
    let key = vlc_sub_cache_key(&imdb, season, episode);
    let cached = vlc_sub_cache_path(&state.media_dir, &key);
    let known = || {
        // Answer a known-missing subtitle instantly rather than re-running the whole
        // lookup for each of VLC's retries.
        if let Some(at) = lock_recover(&state.sub_missing).get(&key) {
            if at.elapsed() < SUB_MISSING_TTL {
                return Some(None);
            }
        }
        // A cached file that is merely present is not enough — an empty or truncated
        // one would be served forever. 200 bytes is the same non-trivial bar
        // `extract_embedded_subtitle` applies to a freshly extracted track.
        let size = std::fs::metadata(&cached).map(|m| m.len()).unwrap_or(0);
        (size > 200).then(|| Some(cached.clone()))
    };
    if let Some(answer) = known() {
        return answer;
    }
    let _one_at_a_time = state.sub_fetch.lock().await;
    if let Some(answer) = known() {
        return answer;
    }
    let local_source: Option<std::path::PathBuf> = resolve_local_file_for_result(state, id, pin)
        .into_iter()
        .chain(resolve_local_file_lenient(state, id, pin))
        .map(|(p, _)| p)
        .find(|p| is_physically_full(p, 0));
    // VLC shows the file's own track by itself (`sub-language=en,eng` in the playlist). Taking it
    // out first reads the whole file, five minutes for 24 GB, and VLC waits for it.
    if let Some(src) = local_source.as_deref() {
        if crate::subtitles::has_embedded_track(src, "eng").await {
            // Not noted as missing: another release of the same episode may lack the track.
            return None;
        }
    }
    let client = reqwest::Client::new();
    let fetched = crate::subtitles::fetch_subtitles(
        &client,
        &imdb,
        season,
        episode,
        "eng", // OpenSubtitles uses ISO 639-2 ("eng"), not "en" — same as the cast path
        &state.media_dir,
        // Pass the SOURCE when a COMPLETE local file exists, which unlocks the two rungs
        // the Chromecast path has always had: the embedded text track (synced by
        // construction) and, failing that, alass alignment of the OpenSubtitles file.
        // Gated on PHYSICAL completeness, not merely on a path resolving: alass needs to
        // read the whole file, and the lenient resolver passes a sparse partial.
        local_source.as_deref(),
    )
    .await
    .ok()
    .flatten();
    if fetched.is_none() {
        lock_recover(&state.sub_missing).insert(key.clone(), Instant::now());
        return None;
    }
    // `fetch_subtitles` returns the VTT path but writes the SRT beside it; VLC wants
    // the SRT. Copy it under the per-episode key so the next play is instant and a
    // different title cannot overwrite it.
    let shared_srt = state.media_dir.join("subtitle_eng.srt");
    if std::fs::metadata(&shared_srt).map(|m| m.len()).unwrap_or(0) <= 200 {
        lock_recover(&state.sub_missing).insert(key.clone(), Instant::now());
        return None;
    }
    if let Some(dir) = cached.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    lock_recover(&state.sub_missing).remove(&key);
    match std::fs::copy(&shared_srt, &cached) {
        Ok(_) => {
            tracing::info!("VLC subtitle cached: {}", cached.display());
            Some(cached)
        }
        Err(e) => {
            tracing::warn!("VLC subtitle cache write failed ({e}) — serving uncached");
            Some(shared_srt)
        }
    }
}

/// Kick off a background subtitle warm for this result, at most once per episode
/// key. Lifetime: one bounded fetch that completes on its own; the guard set is
/// what stops the ~1.5s readiness poll from spawning a new one every tick.
fn spawn_vlc_subtitle_warm(state: &SharedState, id: usize, pin: VlcPin<'_>) {
    let search = vlc_search(state, pin);
    let Some(imdb) = search
        .as_ref()
        .and_then(|s| s.show.as_ref())
        .and_then(|sh| sh.imdb_id.clone())
        .filter(|i| !i.is_empty())
    else {
        return;
    };
    let (season, episode) = match search.as_ref().and_then(|s| s.searching.as_ref()) {
        Some(e) => (Some(e.season), Some(e.episode)),
        None => (None, None),
    };
    let key = vlc_sub_cache_key(&imdb, season, episode);
    {
        let mut warmed = lock_recover(&state.sub_warmed);
        if !warmed.insert(key.clone()) {
            return;
        }
    }
    let state = state.clone();
    let owned_ih = pin.ih.map(str::to_string);
    let fi = pin.fi;
    tokio::spawn(async move {
        let found = ensure_vlc_subtitle(
            &state,
            id,
            VlcPin {
                ih: owned_ih.as_deref(),
                fi,
            },
        )
        .await;
        if found.is_none() {
            // Nothing exists for this title — allow a later retry (OpenSubtitles
            // gains files for a fresh episode over the following days).
            lock_recover(&state.sub_warmed).remove(&key);
            tracing::info!("no English subtitle to add for {key}");
        }
    });
}

/// `GET /vlc/{id}/sub.srt` — external English subtitle for the VLC path (native
/// decode = no burn-in). Served from the per-episode cache when warm, else fetched
/// on demand.
///
/// 2026-09-05: this endpoint was live and correct for months while reaching VLC
/// exactly never. The playlist attached it as `#EXTVLCOPT:input-slave=...`, and
/// VLC ignores `input-slave` when it arrives from a playlist file (verified by
/// experiment: the same URL fetched when passed as a command-line flag, not
/// fetched when passed in an m3u). It is now passed as `--input-slave` by the
/// `vlc://` handler instead. Every release before Star City S01E06 shipped an
/// embedded English track, which is why nothing looked broken.
async fn handle_vlc_sub(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<usize>,
    axum::extract::Query(pin): axum::extract::Query<VlcPinQuery>,
) -> axum::response::Response {
    let id = remap_id_by_infohash(&state, id, VlcPin::from_query(&pin));
    // VLC shows nothing until this is answered. The fetch begun by the readiness poll goes on
    // without it, so a subtitle that comes too late is there for the next play.
    let found = tokio::time::timeout(
        VLC_SUB_WAIT,
        ensure_vlc_subtitle(&state, id, VlcPin::from_query(&pin)),
    )
    .await;
    if found.is_err() {
        tracing::warn!("VLC starts without its subtitle: not here after {VLC_SUB_WAIT:?}");
    }
    match found.ok().flatten() {
        Some(path) => match tokio::fs::read(&path).await {
            Ok(bytes) => axum::response::Response::builder()
                .status(200)
                .header("Content-Type", "application/x-subrip")
                .body(axum::body::Body::from(bytes))
                .unwrap(),
            Err(_) => (axum::http::StatusCode::NOT_FOUND, "no sub file").into_response(),
        },
        None => (axum::http::StatusCode::NOT_FOUND, "no subtitles found").into_response(),
    }
}

async fn handle_vlc_playlist(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<usize>,
    axum::extract::Query(pin): axum::extract::Query<VlcPinQuery>,
) -> axum::response::Response {
    // Pin here too: VLC re-requests the playlist on its own after a spela
    // restart, when no pin survives. Safe because `pin_vlc_search` only ever
    // copies a list that actually contains this release.
    pin_vlc_search(&state, VlcPin::from_query(&pin));
    let id = remap_id_by_infohash(&state, id, VlcPin::from_query(&pin));
    let Some((_, _, name, audio_lang, resume_imdb)) =
        resolve_result_for_vlc(&state, id, VlcPin::from_query(&pin))
    else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "Result not found — search again."})),
        )
            .into_response();
    };
    let base = format!("http://{}:{}", state.config.stream_host, state.config.port);
    // Auto-resume: seek VLC to the saved position (like Chromecast does) — but ONLY
    // when the whole file is on disk (complete local/library file, or a finished
    // download). A still-downloading torrent has only head+tail primed (prefetch_ends),
    // so a resume-seek into the undownloaded MIDDLE makes VLC open the item and buffer
    // forever — every source failing identically because the resume is keyed to the
    // movie, not the source (The Nice Guys, 2026-08-06). A partial torrent therefore
    // starts at 0: the head is present, so it plays immediately + downloads
    // sequentially (the user can seek forward as it fills). (byte-offset prefetch of
    // the exact resume point is unreliable here — the recorded duration can mismatch
    // the current source, so seconds→byte is wrong; whole-file-present is the robust
    // gate. A partial-torrent resume-to-downloaded-point refinement is a TODO.)
    // "Complete" must mean PHYSICALLY FULL (non-sparse), not merely resolvable: the
    // lenient resolver matches any ≥100MB non-sparse file, so a half-downloaded
    // sparse torrent (e.g. 1GB of a 20GB 4K) would otherwise count as complete and
    // re-introduce the resume-into-a-hole hang. is_physically_full(_, 0) = blocks
    // cover the whole logical size.
    let complete_on_disk = resolve_local_file_for_result(&state, id, VlcPin::from_query(&pin))
        .or_else(|| resolve_local_file_lenient(&state, id, VlcPin::from_query(&pin)))
        .map(|(path, _)| is_physically_full(&path, 0))
        .unwrap_or(false);
    let resume = if complete_on_disk {
        AppState::load(&state.state_dir).get_position(resume_imdb, Some(name.clone()))
    } else {
        0.0
    };
    let start_opt = if resume > 30.0 {
        format!("#EXTVLCOPT:start-time={}\n", resume as u64)
    } else {
        String::new()
    };
    // `#EXTVLCOPT:audio-language` steers VLC to the original-language track on the
    // .m3u path; `?al=` carries the same to the vlc:// handler (which forwards it
    // as `--audio-language`). Both make VLC honor spela's "never a dub" rule.
    // `network-caching=3000`: VLC's default HTTP buffer is ~1000ms, which underruns
    // on seeks/jitter and triggers the macOS auhal audio-output resets (VideoLAN
    // #8556) + stream drops we chased 2026-08-03. A 3s buffer is the research-backed
    // mitigation (partial — it can't cure auhal's internal race, but cuts its
    // frequency). Mirrored as `--network-caching=3000` in the vlc:// handler.
    // A resumed play needs more buffer runway while the download ramps at the seek
    // offset; a fresh start streams sequentially, so the 3s default is fine there.
    let netcache = if start_opt.is_empty() { 3000 } else { 8000 };
    // 2026-09-05: the external English subtitle is NOT attached here any more.
    // `#EXTVLCOPT:input-slave=` was silently ignored for the whole life of this
    // feature — VLC refuses `input-slave` when it comes from a playlist file (it
    // can read arbitrary paths, so it is not on VLC's playlist-safe option list).
    // Verified by experiment: the same URL fetched when passed as `--input-slave`
    // on the command line, and produced zero requests when passed in an m3u. The
    // `vlc://` handler now passes it as a flag; `sub-language=en,eng` below still
    // selects an EMBEDDED English track when the release ships one, which is why
    // this looked like it worked until a release turned up with only French.
    let sub_opt = String::new();
    // `ih`+`fi` pin this URL to the FILE, not to a position in last_search and
    // not merely to a torrent. VLC re-requests it on every reconnect and seek,
    // and a search run meanwhile would otherwise repoint the id at a different
    // release mid-playback. The file half is what makes a season pack safe: one
    // torrent holds the whole season, so the hash alone names every episode of
    // it equally (2026-09-28 — E06 replayed E05 instantly). Empty when the
    // result carries no infohash (library plays), which is harmless:
    // `remap_id_by_infohash` then just keeps the positional id.
    let ih_q = match pin
        .ih
        .clone()
        .filter(|h| !h.is_empty())
        .map(|h| (h, pin.fi))
        .or_else(|| infohash_for_result(&state, id))
    {
        Some((h, Some(i))) => format!("&ih={}&fi={}", h, i),
        Some((h, None)) => format!("&ih={}", h),
        None => String::new(),
    };
    let body = format!(
        "#EXTM3U\n#EXTINF:-1,{}\n#EXTVLCOPT:audio-language={}\n#EXTVLCOPT:sub-language=en,eng\n#EXTVLCOPT:network-caching={}\n{}{}{}/vlc/{}/stream?al={}{}\n",
        name, audio_lang, netcache, sub_opt, start_opt, base, id, audio_lang, ih_q
    );
    axum::response::Response::builder()
        .status(200)
        .header("Content-Type", "audio/x-mpegurl")
        .header(
            "Content-Disposition",
            format!("attachment; filename=\"{}.m3u\"", name),
        )
        .header("Content-Length", body.len().to_string())
        .body(axum::body::Body::from(body))
        .unwrap()
}

async fn handle_hls_master(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("?");
    tracing::info!("HLS master hit: ua={:?}", ua);
    let generated_master_path = resolve_media_dir(&state)
        .join("transcoded_hls")
        .join("master.m3u8");
    if generated_master_path.exists() {
        // ffmpeg's -master_pl_name writes the real CODECS derived from the copied
        // stream. For HEVC it emits a ".B01"-style constraint-flags tail that
        // Chrome's MSE REJECTS (hvc1.2.4.L150.B01 → isTypeSupported=false), so
        // hls.js refuses the whole manifest (manifestIncompatibleCodecsError) and
        // 4K/HEVC won't play in the browser. Strip that tail → hvc1.2.4.L150,
        // which IS accepted. The init.mp4 hvc1 box is untouched, so the decoder
        // still gets the true profile/level. (2026-07-13)
        if let Ok(raw) = tokio::fs::read_to_string(&generated_master_path).await {
            let fixed = normalize_hls_master_codecs(&raw);
            return axum::response::Response::builder()
                .status(200)
                .header("Content-Type", "application/vnd.apple.mpegurl")
                .header("Cache-Control", "no-cache")
                .header("Content-Length", fixed.len().to_string())
                .header("Accept-Ranges", "bytes")
                .body(axum::body::Body::from(fixed))
                .unwrap();
        }
        return serve_static_with_range(
            generated_master_path,
            "application/vnd.apple.mpegurl",
            &headers,
        )
        .await;
    }
    // Make sure the media playlist actually exists before claiming the
    // master is valid — otherwise the receiver will fetch the master, then
    // request playlist.m3u8 immediately, then 404, then bail.
    let media_playlist_path = resolve_media_dir(&state)
        .join("transcoded_hls")
        .join("playlist.m3u8");
    if !media_playlist_path.exists() {
        tracing::warn!(
            "HLS master requested but media playlist missing at {:?}",
            media_playlist_path
        );
        return axum::response::Response::builder()
            .status(404)
            .header("Content-Type", "text/plain")
            .body(axum::body::Body::from("Media playlist not yet ready"))
            .unwrap();
    }

    // CODECS string for spela's standard transcode pipeline:
    //   - avc1.640028 = H.264 High profile, level 4.0 (1080p30 well within)
    //   - mp4a.40.2   = MPEG-4 AAC LC
    // BANDWIDTH is a hint for ABR; for a single-rendition stream it doesn't
    // need to be exact. 6 Mbps matches the typical NVENC preset p4 cq 23
    // output for 1080p H.264 + AAC stereo 192 kbps.
    let master = "#EXTM3U\n\
                  #EXT-X-VERSION:3\n\
                  #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\n\
                  playlist.m3u8\n";

    axum::response::Response::builder()
        .status(200)
        .header("Content-Type", "application/vnd.apple.mpegurl")
        .header("Cache-Control", "no-cache")
        .header("Content-Length", master.len().to_string())
        .header("Accept-Ranges", "bytes")
        .body(axum::body::Body::from(master))
        .unwrap()
}

/// Serve the HLS fmp4 init segment (moov box). Only used for the legacy
/// fmp4 path. With the Apr 15, 2026 switch to MPEG-TS segments this is a
/// 404 (no file) for any new play, kept registered for the legacy fmp4
/// fallback path.
async fn handle_hls_init(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("?");
    tracing::info!("HLS init.mp4 hit: ua={:?}", ua);
    let path = resolve_media_dir(&state)
        .join("transcoded_hls")
        .join("init.mp4");
    serve_static_with_range(path, "video/mp4", &headers).await
}

/// Serve an individual HLS MPEG-TS segment. The segment name is taken from
/// the URL path component (`/hls/seg_00042.ts`) and joined onto
/// `transcoded_hls/` after a strict whitelist check that prevents path
/// traversal: only ASCII alphanumerics, `_`, `-`, and `.` are allowed, the
/// final extension must be `.ts`, and the total length is capped at 64 chars.
///
/// Also accepts `.m4s` for the legacy fmp4 path and `.m3u8` for ffmpeg's
/// per-variant playlists in the adaptive ladder path.
async fn handle_hls_segment(
    State(state): State<SharedState>,
    axum::extract::Path(segment): axum::extract::Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    // Path traversal / abuse hardening: reject anything that isn't a tame
    // segment filename. We want only `seg_NNNNN.ts` (or `.m4s` / variant
    // `.m3u8` playlists) to be resolvable through this endpoint.
    let safe = !segment.is_empty()
        && segment.len() <= 64
        && (segment.ends_with(".ts") || segment.ends_with(".m4s") || segment.ends_with(".m3u8"))
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        && !segment.contains("..");
    if !safe {
        tracing::warn!("HLS segment request rejected as unsafe: {:?}", segment);
        return axum::response::Response::builder()
            .status(403)
            .header("Content-Type", "text/plain")
            .body(axum::body::Body::from("Forbidden"))
            .unwrap();
    }
    let content_type: &'static str = if segment.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if segment.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    };
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("?");
    let range = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    tracing::info!(
        "HLS segment hit: {} ({}) ua={:?} range={:?}",
        segment,
        content_type,
        ua,
        range
    );
    *lock_recover(&state.last_segment_hit) = Some(std::time::Instant::now());
    let path = resolve_media_dir(&state)
        .join("transcoded_hls")
        .join(&segment);

    // Apr 29, 2026: VOD-padded manifest mode requires us to long-poll for
    // segments that the receiver requested based on the predicted manifest
    // but ffmpeg hasn't written yet. Without this, the receiver gets a
    // 404, gives up on that segment, and may stop playback entirely.
    //
    // Wait up to 28 s (under the typical 30 s receiver HTTP timeout) for
    // the file to appear, polling the filesystem every 200 ms. ffmpeg's
    // HLS muxer uses temp_file flag, so the file appears atomically at
    // its final path only when fully written — no torn reads.
    //
    // If timeout: serve 503 with Retry-After. Receiver will retry with a
    // new request, which restarts the wait. This handles the edge case
    // where ffmpeg falls slightly behind playback (transcode pace varies)
    // — receiver pauses briefly, then resumes once segment lands.
    //
    // For segments well past actual content (predicted+buffer overshoot),
    // the file never appears and the timeout fires repeatedly. Each
    // request burns 28 s wall, then 503 Retry-After. Receiver eventually
    // gives up and ends playback near the right spot.
    if state.config.vod_manifest_padded && !path.exists() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(28);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if path.exists() {
                tracing::debug!("HLS segment {} appeared after long-poll wait", segment);
                break;
            }
            if std::time::Instant::now() >= deadline {
                tracing::info!(
                    "HLS segment {} not produced within 28 s — returning 503 Retry-After",
                    segment
                );
                return axum::response::Response::builder()
                    .status(503)
                    .header("Retry-After", "10")
                    .header("Content-Type", "text/plain")
                    .body(axum::body::Body::from("segment not yet available; retry"))
                    .unwrap();
            }
        }
    }

    serve_static_with_range(path, content_type, &headers).await
}

/// Serve the current subtitle WebVTT file.
async fn handle_cast_receiver_subs(State(state): State<SharedState>) -> impl IntoResponse {
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    let media_dir = std::fs::canonicalize(&media_dir).unwrap_or(media_dir);
    let vtt_path = media_dir.join("subtitle_eng.vtt");
    match tokio::fs::read_to_string(&vtt_path).await {
        Ok(data) => axum::response::Response::builder()
            .header("Content-Type", "text/vtt; charset=utf-8")
            .header("Access-Control-Allow-Origin", "*")
            .body(axum::body::Body::from(data))
            .unwrap(),
        Err(_) => axum::response::Response::builder()
            .status(404)
            .body(axum::body::Body::from("No subtitles available"))
            .unwrap(),
    }
}

/// Return current stream config for the receiver to self-configure.
/// This works around rust_cast's Media struct not supporting tracks/customData.
async fn handle_cast_config(State(state): State<SharedState>) -> Json<Value> {
    let app_state = AppState::load(&state.state_dir);
    let current = app_state.current.as_ref();

    let title = current.map(|c| c.title.as_str()).unwrap_or("");
    let imdb_id = current.and_then(|c| c.imdb_id.as_deref()).unwrap_or("");

    // Check if intro exists
    let intro_url = crate::transcode::find_intro().map(|_| {
        format!(
            "http://{}:{}/cast-receiver/intro.mp4",
            state.config.stream_host, state.config.port
        )
    });

    // Check if subtitles exist
    let mut media_dir = state.media_dir.clone();
    if media_dir.to_string_lossy().starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            media_dir = home.join(media_dir.strip_prefix("~/").unwrap());
        }
    }
    let media_dir = std::fs::canonicalize(&media_dir).unwrap_or(media_dir);
    let subs_vtt = media_dir.join("subtitle_eng.vtt");
    let subtitle_url = if subs_vtt.exists() {
        Some(format!(
            "http://{}:{}/cast-receiver/subs.vtt",
            state.config.stream_host, state.config.port
        ))
    } else {
        None
    };

    // Get resume position
    let resume_pos = app_state.get_position(
        if imdb_id.is_empty() {
            None
        } else {
            Some(imdb_id.to_string())
        },
        if title.is_empty() {
            None
        } else {
            Some(title.to_string())
        },
    );
    let resume_pos = if resume_pos > 0.0 {
        Some(resume_pos)
    } else {
        None
    };

    Json(json!({
        "title": title,
        "imdb_id": imdb_id,
        "intro_url": intro_url,
        "subtitle_url": subtitle_url,
        "subtitle_lang": "English",
        "subtitle_lang_code": "en",
        "duration": current.and_then(|c| c.duration),
        "resume_position": resume_pos,
        "seek_restart_url": format!("http://{}:{}/api/seek-restart", state.config.stream_host, state.config.port),
    }))
}

#[derive(Deserialize)]
struct SeekRestartRequest {
    t: f64,
}

/// Restart the transcode from a new position (server-side seek).
async fn handle_seek_restart(
    State(state): State<SharedState>,
    Json(req): Json<SeekRestartRequest>,
) -> Json<Value> {
    // Apr 30, 2026 (M6): reject non-finite seek values BEFORE clamping.
    // f64::NaN.max(0.0) returns NaN (preserves NaN), and the value would
    // flow into ffmpeg's -ss arg if/when this stub gets implemented.
    if !req.t.is_finite() {
        return Json(json!({"error": "seek position must be finite"}));
    }
    let seek_seconds = req.t.max(0.0);

    // Kill current ffmpeg
    if let Some(pid) = lock_recover(&state.ffmpeg_pid).take() {
        torrent::kill_pid(pid);
    }
    // Delete old transcoded file
    let transcoded = state.media_dir.join("transcoded_aac.mp4");
    if transcoded.exists() {
        let _ = std::fs::remove_file(&transcoded);
    }

    // Get current stream's webtorrent URL from state
    let app_state = AppState::load(&state.state_dir);
    let _server_url = match &app_state.current {
        Some(c) => {
            // The URL might be the transcode endpoint — we need the original webtorrent URL
            // which is stored as the first webtorrent URL on port 8888
            if c.url.contains("/stream/transcode") {
                // Reconstruct from webtorrent log or use a stored field
                // For now, check if webtorrent is still running and serving
                format!("http://{}:8888", state.config.stream_host)
            } else {
                c.url.clone()
            }
        }
        None => return Json(json!({"error": "No active stream"})),
    };

    // TODO: Restart ffmpeg with -ss offset from the webtorrent source
    // This requires knowing the exact webtorrent URL, which we should store in state
    tracing::info!(
        "Seek-restart to {:.0}s requested (implementation pending full webtorrent URL tracking)",
        seek_seconds
    );

    // For now, return the existing stream URL — full implementation needs webtorrent URL in state
    Json(json!({
        "status": "ready",
        "stream_url": format!("http://{}:{}/stream/transcode", state.config.stream_host, state.config.port),
        "seek_to": seek_seconds,
    }))
}

#[derive(Deserialize)]
struct PositionRequest {
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    t: f64,
    duration: Option<f64>,
}

#[derive(Deserialize)]
struct PositionQuery {
    imdb_id: Option<String>,
    title: Option<String>,
}

/// Save resume position for a movie/show.
async fn handle_save_position(
    State(state): State<SharedState>,
    Json(req): Json<PositionRequest>,
) -> Json<Value> {
    // Apr 30, 2026 (M7): validate inputs before they reach state.json.
    // - imdb_id must look like a real IMDb ID (or its per-episode form)
    // - title must be reasonably sized (cap 256 chars)
    // - t must be finite (NaN/inf would silently corrupt save_position_smart)
    if req.imdb_id.is_none() && req.title.is_none() {
        return Json(json!({"error": "Missing imdb_id and title"}));
    }
    if let Some(id) = req.imdb_id.as_deref() {
        if !is_valid_imdb_id(id) {
            return Json(json!({"error": "Invalid imdb_id format"}));
        }
    }
    if let Some(t) = req.title.as_deref() {
        if t.len() > 256 {
            return Json(json!({"error": "Title too long (max 256 chars)"}));
        }
    }
    if !req.t.is_finite() {
        return Json(json!({"error": "Position must be finite"}));
    }
    let mut app_state = AppState::load(&state.state_dir);
    let (key, saved) =
        app_state.save_position_smart(req.imdb_id.clone(), req.title.clone(), req.t, req.duration);
    if saved {
        let _ = app_state.save(&state.state_dir);
    }
    Json(json!({"status": if saved { "saved" } else { "ignored" }, "key": key, "t": req.t}))
}

/// Get resume position for a movie/show.
async fn handle_get_position(
    State(state): State<SharedState>,
    Query(query): Query<PositionQuery>,
) -> Json<Value> {
    // The scrubber wants the LIVE position of the active stream, NOT the resume
    // HWM (max-only → never reflects a backward seek → snap-back bug). Prefer
    // the live cell when it matches the queried title; else fall back to the
    // HWM (harmless — the scrubber always queries the active stream's title).
    let live = scrubber_live_position(
        lock_recover(&state.live_position).as_ref(),
        query.title.as_deref(),
    );
    // 2026-08-04: duration from the live cell (VLC watcher feeds it) so the VLC
    // scrubber has a max; 0 when unknown (Chromecast reads dur from /status).
    let dur = {
        let g = lock_recover(&state.live_position);
        g.as_ref()
            .filter(|lp| Some(lp.title.as_str()) == query.title.as_deref())
            .map(|lp| lp.dur)
            .unwrap_or(0.0)
    };
    let stalled = {
        let g = lock_recover(&state.live_position);
        g.as_ref()
            .filter(|lp| Some(lp.title.as_str()) == query.title.as_deref())
            .map(|lp| lp.stalled)
            .unwrap_or(false)
    };
    // VLC quit. The remote tears its Now-view down on this rather than waiting
    // for a human to press Stop on a player that is already gone.
    let gone = {
        let g = lock_recover(&state.live_position);
        g.as_ref()
            .filter(|lp| Some(lp.title.as_str()) == query.title.as_deref())
            .map(|lp| lp.gone)
            .unwrap_or(false)
    };
    // Cloned before `query.title` is moved into get_position below — the quality
    // label needs the same title guard every other field here uses.
    let title_for_label = query.title.clone();
    let pos = match live {
        Some(p) => p,
        None => AppState::load(&state.state_dir).get_position(query.imdb_id.clone(), query.title),
    };
    // RUNWAY while playing — the number that would have warned Fredrik the 4K stall was
    // coming instead of surprising him at 5:56. Measured from the CURRENT playhead, since
    // that is where the question "how much can I still watch" is asked from. Best-effort:
    // absent for a Chromecast stream or a complete local file, where it means nothing.
    let runway = active_vlc_runway_secs(&state, pos, dur);
    // What the DECODER says it is playing, for the quality label. Absent until the
    // bridge has reported once, and absent entirely on the Chromecast path — the
    // remote simply shows no label rather than guessing from the release name,
    // which is the thing that would be wrong exactly when it matters.
    let (vres, vcodec) = {
        let g = lock_recover(&state.live_position);
        g.as_ref()
            .filter(|lp| Some(lp.title.as_str()) == title_for_label.as_deref())
            .map(|lp| (lp.video_resolution.clone(), lp.video_codec.clone()))
            .unwrap_or((None, None))
    };
    // What the file IS, probed with ffprobe from the bytes actually being served.
    // This is the number the label shows: file bitrate, which is what produces
    // compression artefacts and what a gigabyte of mobile quota buys — not VLC's
    // instantaneous demux rate, which moves with buffering and says nothing about
    // the encode.
    let quality = {
        let path = lock_recover(&state.serving_path).clone();
        path.and_then(|p| lock_recover(&state.media_probe).get(&p).cloned())
    };
    Json(json!({
        "imdb_id": query.imdb_id, "t": pos, "dur": dur, "gone": gone,
        "video_resolution": vres, "video_codec": vcodec, "quality": quality,
        "runway_secs": runway,
        "stalled": stalled,
    }))
}

/// Contiguous runway in seconds for whichever torrent the VLC path is currently serving.
///
/// Returns None when there is no such torrent (Chromecast stream, complete local file, or
/// nothing playing) — the caller then simply shows no runway rather than a wrong zero.
fn active_vlc_runway_secs(state: &SharedState, playhead: f64, dur: f64) -> Option<f64> {
    if dur <= 0.0 {
        return None;
    }
    let tid = *lock_recover(&state.vlc_torrents).last()?;
    let p = state.torrent_engine.progress(tid)?;
    if p.finished || p.bytes_total == 0 {
        return None;
    }
    let rel = state.torrent_engine.file_relative_path(tid, 0)?;
    let path = resolve_media_dir(state).join(rel);
    let from_byte = (playhead / dur * p.bytes_total as f64) as u64;
    disk::runway_secs(path.as_path(), from_byte, p.bytes_total, dur)
}

/// Pure decision for the scrubber's live position: return the live cell's
/// absolute position ONLY when it belongs to the queried stream (title match),
/// else `None` so the caller falls back to the resume HWM. The title guard
/// prevents a stale live position from a prior stream leaking into a new one.
fn scrubber_live_position(live: Option<&LivePosition>, queried_title: Option<&str>) -> Option<f64> {
    match (live, queried_title) {
        (Some(lp), Some(t)) if lp.title == t => Some(lp.abs_secs),
        _ => None,
    }
}

/// Reset resume position for a movie/show.
async fn handle_reset_position(
    State(state): State<SharedState>,
    Json(req): Json<PositionQuery>, // Reuse PositionQuery but it's a JSON body in POST
) -> Json<Value> {
    if req.imdb_id.is_none() && req.title.is_none() {
        return Json(json!({"error": "Missing imdb_id and title"}));
    }
    let mut app_state = AppState::load(&state.state_dir);
    let key = app_state.reset_position(req.imdb_id, req.title);
    let _ = app_state.save(&state.state_dir);
    Json(json!({"status": "reset", "key": key}))
}

/// Force a retry of the current stream.
async fn handle_retry(State(_state): State<SharedState>) -> Json<Value> {
    // TODO: Implement retry logic — load next search result and cast
    tracing::info!("Stream retry requested by Cast receiver");
    Json(json!({"status": "retry_requested"}))
}

/// Parse a Range header value into an open-ended start offset.
/// Only supports "bytes=N-" (open-ended). Bounded ranges ("bytes=N-M") return None
/// because our file is growing and we can't honor a fixed end byte.
fn parse_range_start(range_header: Option<&str>) -> u64 {
    range_header
        .and_then(|range_str| {
            let range_str = range_str.strip_prefix("bytes=")?;
            let dash_pos = range_str.find('-')?;
            let start_str = &range_str[..dash_pos];
            let after_dash = &range_str[dash_pos + 1..];
            if !after_dash.is_empty() {
                return None; // Bounded range — ignore
            }
            start_str.parse::<u64>().ok()
        })
        .unwrap_or(0)
}

// --- Helpers ---

fn get_current_device(state: &ServerState) -> String {
    let app_state = AppState::load(&state.state_dir);
    app_state
        .current
        .and_then(|c| c.target.split_once(':').map(|x| x.1).map(String::from))
        .or(app_state.preferences.chromecast_name)
        .unwrap_or_else(|| state.config.default_device.clone())
}

// Removed May 7, 2026 — `is_process_running(pid)` compared a librqbit
// torrent ID against the OS PID space and "worked" only by coincidence.
// `handle_status` now uses `crate::torrent::any_spela_ffmpeg_alive` +
// `is_torrent_alive` for a real liveness signal. If you find yourself
// reaching for the old helper, you almost certainly want one of those.

/// Chromecast receivers must always load the HLS master playlist.
///
/// Raw `/torrent/...` and `file://` URLs are only valid from the media host's
/// perspective; they are not a stable delivery surface for the receiver. The
/// page in a browser (`phone`) opens `/hls/master.m3u8` and nothing else, so a
/// direct address left it with a 404. For other targets, keep the existing
/// "direct unless processing is needed" behavior.
fn should_use_hls_for_playback(
    target: &str,
    need_audio_tc: bool,
    need_video_tc: bool,
    has_intro: bool,
    has_subtitles: bool,
    is_local: bool,
) -> bool {
    matches!(target, "chromecast" | "phone")
        || need_audio_tc
        || need_video_tc
        || has_intro
        || has_subtitles
        || is_local
}

/// Has ffmpeg written the last piece of every variant? It closes a playlist when it ends.
fn converted_to_the_end(hls_dir: &std::path::Path) -> bool {
    let playlists = ["playlist.m3u8", "stream_0.m3u8", "stream_1.m3u8"];
    let mut there = playlists
        .iter()
        .filter_map(|p| std::fs::read_to_string(hls_dir.join(p)).ok())
        .peekable();
    there.peek().is_some() && there.all(|p| p.contains("#EXT-X-ENDLIST"))
}

fn default_codec_info() -> transcode::CodecInfo {
    transcode::CodecInfo {
        video_codec: None,
        audio_codec: None,
        duration: None,
        height: None,
        audio_stream: "0:a:0".to_string(),
        audio_index: 0,
    }
}

/// Local-disk + Chromecast plays enter the "smart cast-gate"
/// (`wait_for_complete_hls_before_cast`), which fast-casts as soon as the
/// transcode has demonstrably raced ahead of playback and only falls back
/// to full pre-transcode for pathologically slow transcodes. See that fn +
/// `race_ahead_safe` for the full rationale and the May-12-2026
/// Chesterton's-Fence context.
fn should_wait_for_complete_hls_before_cast(target: &str, is_local: bool) -> bool {
    target == "chromecast" && is_local
}

/// HLS segment duration (`-hls_time` in the ffmpeg args). Content-seconds
/// buffered ≈ `segments * SEG_DURATION_SECS`.
const SEG_DURATION_SECS: f64 = 6.0;

/// Has the local-file transcode demonstrably "raced ahead" far enough that
/// the Chromecast can **never** catch the HLS frontier before ffmpeg writes
/// `#EXT-X-ENDLIST` — making the May-12-2026 CrKey-1.56 mid-stream
/// frontier-wedge mathematically impossible WITHOUT pre-transcoding the
/// whole movie?
///
/// Math: let transcode speed = S× realtime, Chromecast plays at 1×.
/// Frontier position at wall time `t` = `S·t` content-seconds; the
/// receiver's playback position = `t − t_cast`. A frontier "catch"
/// requires `t − t_cast ≥ S·t` ⇒ `t·(1 − S) ≥ t_cast`. For `S ≥ 1` the
/// LHS ≤ 0 < `t_cast`: **no solution — the frontier is never caught**, and
/// ENDLIST lands at `D/S ≤ D`, well before playback finishes at
/// `t_cast + D`. So the full pre-transcode is only genuinely required when
/// `S < 1` (transcode slower than realtime — huge source + heavy filters).
///
/// We require `S ≥ 1.5` (a jitter/network margin over the theoretical
/// `S ≥ 1` bound) AND ≥120 s of content already buffered (an absolute
/// cushion independent of the speed estimate), measured cumulatively from
/// transcode start (robust to per-scene encode-rate variance). A
/// transcode that never satisfies this keeps waiting for the full
/// ENDLIST set — the original May-12 safety net, now scoped to only the
/// cases that actually need it instead of every local play.
///
/// Pure — unit-tested.
fn race_ahead_safe(content_buffered_secs: f64, wall_elapsed_secs: f64) -> bool {
    // 2026-07-04: lead cut 120s → 12s (2 segments) per Fredrik's "start ASAP,
    // like WebTorrent did — most torrents streamable in under 6s" feedback.
    // The frontier-catch proof above only needs S ≥ 1 for the gap to GROW
    // forever, so any positive lead is safe WHILE the transcode stays ahead;
    // MIN_SPEED = 1.5 is the real safety gate AND the adaptivity Fredrik asked
    // for — a strong source (fast transcode) clears it in seconds and starts
    // early; a weak/uncertain source (S < 1.5) keeps waiting on its own. 12s is
    // ~2 HLS segments — enough for the receiver to start without an immediate
    // rebuffer. cast_health_monitor is the backstop if S later dips below 1.
    const MIN_LEAD_SECS: f64 = 12.0;
    const MIN_SPEED: f64 = 1.5;
    // Don't trust a speed estimate from the first few seconds (ffmpeg
    // spin-up / NVENC init burst is not representative of sustained rate).
    const MIN_WALL_SAMPLE_SECS: f64 = 5.0;
    if wall_elapsed_secs < MIN_WALL_SAMPLE_SECS || content_buffered_secs < MIN_LEAD_SECS {
        return false;
    }
    content_buffered_secs / wall_elapsed_secs >= MIN_SPEED
}

/// Smart local-file cast gate: return `Ok` (→ send the Chromecast LOAD) at
/// the EARLIEST moment it is safe, not when the whole movie is transcoded.
///
/// Three success/failure classes (checked every poll):
///   1. **Race-ahead (the fast common case)** — `race_ahead_safe` holds
///      (transcode ≥1.5× realtime + ≥120 s buffered ⇒ frontier-catch is
///      mathematically impossible). Cast NOW; ffmpeg keeps running and
///      writes ENDLIST long before the receiver nears the end. Local files
///      hit this in ~15-25 s — as fast as / faster than a torrent play.
///   2. **ENDLIST present** — a complete VOD set already exists (e.g. a
///      pathologically slow transcode that finished, or a tiny clip). Cast.
///   3. **Fallback wait** — a transcode genuinely slower than ~1.5× that
///      hasn't finished keeps waiting (this IS the original May-12-2026
///      Reliability-Mode behaviour, now scoped to ONLY the slow transcodes
///      that actually need it — the Chesterton's-Fence reason the full
///      pre-transcode existed: CrKey 1.56 wedges mid-stream re-requesting
///      the frontier of a growing playlist when playback can catch it).
///
/// Failure policy (unchanged): ffmpeg exits before any exit-condition →
/// transcode failed; manifest stalls 120 s → wedged; overall timeout =
/// final safety net. `cast_health_monitor` remains the post-LOAD backstop.
async fn wait_for_complete_hls_before_cast(
    manifest_path: &Path,
    ffmpeg_pid: u32,
    source_duration: Option<f64>,
) -> anyhow::Result<()> {
    use std::time::Duration;

    const POLL_INTERVAL_MS: u64 = 500;
    const STALL_TIMEOUT_SECS: u64 = 120;
    const OVERALL_TIMEOUT_FLOOR_SECS: u64 = 300;
    const OVERALL_TIMEOUT_CEILING_SECS: u64 = 14_400; // 4h hard stop

    let hls_dir = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let started_at = tokio::time::Instant::now();
    let mut last_progress_at = started_at;
    let mut last_marker: Option<(u64, usize)> = None;
    let overall_timeout = match source_duration {
        Some(dur) if dur.is_finite() && dur > 0.0 => Duration::from_secs(
            (dur.ceil() as u64).clamp(OVERALL_TIMEOUT_FLOOR_SECS, OVERALL_TIMEOUT_CEILING_SECS),
        ),
        _ => Duration::from_secs(3600),
    };

    loop {
        let mut had_endlist = false;
        let mut manifest_len = 0_u64;
        if let Ok(body) = std::fs::read_to_string(manifest_path) {
            had_endlist = body.contains("#EXT-X-ENDLIST");
            manifest_len = body.len() as u64;
        }

        let seg_count = std::fs::read_dir(&hls_dir)
            .map(|d| {
                d.filter(|e| {
                    e.as_ref()
                        .map(|e| e.path().extension().is_some_and(|ext| ext == "ts"))
                        .unwrap_or(false)
                })
                .count()
            })
            .unwrap_or(0);

        let marker = (manifest_len, seg_count);
        if last_marker != Some(marker) {
            last_marker = Some(marker);
            last_progress_at = tokio::time::Instant::now();
        }

        if had_endlist {
            tracing::info!(
                "HLS completion gate: complete VOD set ready at {:?} ({} segments, waited {:.1}s)",
                hls_dir,
                seg_count,
                started_at.elapsed().as_secs_f64()
            );
            return Ok(());
        }

        // FAST PATH: the transcode has raced far enough ahead that the
        // receiver can never catch the frontier before ENDLIST (see
        // `race_ahead_safe` for the proof). Cast now without waiting for
        // the whole movie — this is what makes a complete local file start
        // as fast as (or faster than) a torrent. ffmpeg keeps running.
        //
        // 2026-07-04: use the PRIMARY-VARIANT segment count, not the total.
        // A multi-variant transcode (-var_stream_map) writes seg_0_*.ts AND
        // seg_1_*.ts — each content-second produces 2 files, so `seg_count`
        // (all .ts) DOUBLE-COUNTS the buffered duration and race_ahead would
        // fire at HALF the real per-variant lead (the receiver plays ONE
        // variant). Undercounting the lead risks the receiver catching the
        // transcode frontier → buffering. Count seg_0_* when present
        // (multi-variant), else all .ts (single-variant seg_%05d.ts).
        let primary_seg_count = std::fs::read_dir(&hls_dir)
            .map(|d| {
                let names: Vec<String> = d
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.ends_with(".ts"))
                    .collect();
                let seg0 = names.iter().filter(|n| n.starts_with("seg_0_")).count();
                if seg0 > 0 {
                    seg0
                } else {
                    names.len()
                }
            })
            .unwrap_or(0);
        let content_buffered = primary_seg_count as f64 * SEG_DURATION_SECS;
        let wall = started_at.elapsed().as_secs_f64();
        if race_ahead_safe(content_buffered, wall) {
            tracing::info!(
                "HLS cast gate: race-ahead established — {:.0}s buffered in {:.0}s wall (~{:.1}x realtime), \
                 frontier-catch impossible; casting now (ffmpeg continues to ENDLIST in background)",
                content_buffered,
                wall,
                content_buffered / wall
            );
            return Ok(());
        }

        let ffmpeg_alive = ffmpeg_pid > 0 && unsafe { torrent::kill_check(ffmpeg_pid) };
        if ffmpeg_pid > 0 && !ffmpeg_alive {
            anyhow::bail!(
                "ffmpeg exited before HLS playlist was finalized with ENDLIST (segments_ready={}, waited={:.1}s)",
                seg_count,
                started_at.elapsed().as_secs_f64()
            );
        }

        if started_at.elapsed() >= overall_timeout {
            anyhow::bail!(
                "timed out after {:.0}s waiting for a completed local HLS set (segments_ready={})",
                overall_timeout.as_secs_f64(),
                seg_count
            );
        }

        if last_progress_at.elapsed() >= Duration::from_secs(STALL_TIMEOUT_SECS) {
            anyhow::bail!(
                "local HLS generation stalled for {:.0}s before ENDLIST (segments_ready={})",
                STALL_TIMEOUT_SECS as f64,
                seg_count
            );
        }

        tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)).await;
    }
}

fn cast_result_to_json(
    result: Result<anyhow::Result<crate::cast::CastResult>, tokio::task::JoinError>,
) -> Json<Value> {
    match result {
        Ok(Ok(r)) => Json(serde_json::to_value(r).unwrap_or(json!({"error": "serialize"}))),
        Ok(Err(e)) => Json(json!({"error": e.to_string()})),
        Err(e) => Json(json!({"error": e.to_string()})),
    }
}

/// v3.7.9 — serve a file from a COMPLETE HLS cache entry, verbatim.
/// `/hls_cache/{key}/{file}`: `key` = a cache-key dir, `file` =
/// `master.m3u8` / `stream_N.m3u8` / `seg_*.ts`. Same strict
/// path-traversal hardening as `handle_hls_segment`, applied to BOTH
/// components. The Chromecast gets ffmpeg's REAL multi-variant master
/// and resolves the variant playlists + segments against it through
/// this same route (no synthetic-master reconciliation — the resolved
/// v3.5.1 blocker). `serve_static_with_range` → Content-Length + Range.
async fn handle_hls_cache_file(
    State(state): State<SharedState>,
    axum::extract::Path((key, file)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    let key_safe = !key.is_empty()
        && key.len() <= 128
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        && !key.contains("..");
    let file_safe = !file.is_empty()
        && file.len() <= 64
        && (file.ends_with(".ts")
            || file.ends_with(".m4s")
            || file.ends_with(".m3u8")
            || file.ends_with(".mp4"))
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        && !file.contains("..");
    if !key_safe || !file_safe {
        tracing::warn!(
            "HLS cache request rejected as unsafe: key={:?} file={:?}",
            key,
            file
        );
        return axum::response::Response::builder()
            .status(403)
            .header("Content-Type", "text/plain")
            .body(axum::body::Body::from("Forbidden"))
            .unwrap();
    }
    if !file.ends_with(".m3u8") {
        *lock_recover(&state.last_segment_hit) = Some(std::time::Instant::now());
    }
    let content_type: &'static str = if file.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if file.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    };
    let md = resolve_media_dir(&state);
    let path = crate::hls_cache::cache_dir_for_key(&md, &key).join(&file);
    // A cached master needs the SAME codec normalization the live one gets
    // (2026-08-31). ffmpeg writes HEVC as `hvc1.2.4.L150.B01`, and Chrome's MSE
    // answers false to isTypeSupported() for that constraint-flags tail, so
    // hls.js rejects the whole manifest with manifestIncompatibleCodecsError.
    // `handle_hls_master` has stripped it since v3.17, but the cache route
    // served the file verbatim — so a cache HIT on any x265 title handed the
    // browser a manifest the live path had been careful to fix. Found while
    // verifying the fMP4 padding fix: /hls/master.m3u8 read `hvc1.2.4.L150`
    // while the cached master for the same episode read `hvc1.2.4.L150.B01`.
    if file == "master.m3u8" {
        if let Ok(body) = tokio::fs::read_to_string(&path).await {
            return axum::response::Response::builder()
                .status(200)
                .header("Content-Type", content_type)
                .header("Access-Control-Allow-Origin", "*")
                .body(axum::body::Body::from(normalize_hls_master_codecs(&body)))
                .unwrap();
        }
    }
    serve_static_with_range(path, content_type, &headers).await
}

#[cfg(test)]
mod tests {
    /// The default-deadline policy the removed wrapper used to express.
    fn should_fail_fast_with_deadline_default(elapsed: u64, segs: usize) -> bool {
        super::should_fail_fast_with_deadline(elapsed, segs, super::FAIL_FAST_STREAM_START_SECS)
    }

    use super::*;

    #[tokio::test]
    async fn newer_play_and_stop_cancel_waiters_without_overlapping_owners() {
        let control = PlaybackControl::default();
        let first = control.replace();
        let owner = control.gate.lock().await;
        let second = control.replace();
        assert!(first.is_cancelled());
        assert!(control.gate.try_lock().is_err());
        let stop = control.replace();
        assert!(second.is_cancelled());
        assert!(!stop.is_cancelled());
        drop(owner);
        let _stop_owner =
            tokio::time::timeout(std::time::Duration::from_secs(1), control.gate.lock())
                .await
                .expect("previous startup must release ownership before stop");
        assert!(
            second.is_cancelled(),
            "queued stale startup must not run after Stop"
        );
    }

    #[tokio::test]
    async fn a_stuck_owner_cannot_make_a_play_or_a_stop_wait_forever() {
        // 2026-10-02: Stop waited on the transcoder gate with no limit, behind a play
        // parked on a Chromecast that never answered. Stop never returned, and every
        // later Play queued behind it.
        let control = PlaybackControl::default();
        let stuck = control.gate.lock().await;
        let started = Instant::now();
        assert!(
            control
                .own(std::time::Duration::from_millis(50))
                .await
                .is_none(),
            "a held gate must time out, not block"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(stuck);
        assert!(
            control
                .own(std::time::Duration::from_millis(50))
                .await
                .is_some(),
            "a free gate is taken at once"
        );
    }

    fn ranked_source(id: usize, magnet: &str) -> crate::search::TorrentResult {
        crate::search::TorrentResult {
            id,
            quality: "1080p".into(),
            title: format!("Example.Release.{id}"),
            seeds: 10,
            size: "1.0 GB".into(),
            source: "test".into(),
            magnet: magnet.into(),
            info_hash: String::new(),
            file_index: None,
            partial_pct: None,
            cam: false,
            other_year: None,
            torrent_title: String::new(),
            languages: Vec::new(),
            dub: None,
            dolby_vision_p5: false,
        }
    }

    fn dead_source() -> Value {
        source_error("Torrent has no active seeds (0% after 12s)".into()).0
    }

    #[test]
    fn every_release_may_race_and_only_once_a_wait() {
        let (mut raced, now) = (HashMap::new(), Instant::now());
        let later = |secs| now + std::time::Duration::from_secs(secs);
        assert!(first_race(&mut raced, "one film", now));
        assert!(!first_race(&mut raced, "one film", later(2)));
        assert!(first_race(&mut raced, "the next film", later(3)));
        assert!(first_race(&mut raced, "one film", later(700)));
    }

    #[test]
    fn the_start_page_prepares_what_its_first_play_buttons_search_for() {
        let cont = [
            json!({"show": "Some Show", "title": "Some Show S01E07", "season": 1, "episode": 7}),
            json!({"show": null, "title": "Other Film", "season": null, "episode": null}),
        ];
        let new =
            [json!({"title": "New Show", "next_unwatched_season": 2, "next_unwatched_episode": 1})];
        let want = |v: &[(&str, bool)]| {
            v.iter()
                .map(|(q, t)| (q.to_string(), *t))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            first_on_home(&cont, &new),
            want(&[("Some Show S01E07", true), ("New Show S02E01", true)])
        );
        assert_eq!(
            first_on_home(&cont[1..], &[]),
            want(&[("Other Film", false)])
        );
        assert_eq!(
            first_on_home(&[], &[json!({"title": "Nothing named"})]),
            want(&[])
        );
    }

    #[test]
    fn handoff_identity_and_season_boundary() {
        assert!(!vlc_gone_matches("Old S01E01", Some("New S01E02")));
        assert!(vlc_gone_matches("Example S01E01", Some("Example S01E01")));
        assert!(!same_series(Some("tt1"), "Example", Some("tt2"), "Example"));
        assert!(same_series(
            Some("tt1"),
            "Localized",
            Some("tt1"),
            "Original"
        ));
        assert!(same_series(None, "Example", None, "example"));
        assert_eq!(
            next_unwatched_skipping((1, 8), (2, 1), &[(1, 8), (2, 6)], &[]),
            Some((2, 1))
        );
        assert_eq!(
            next_unwatched_skipping((2, 1), (2, 1), &[(1, 8), (2, 6)], &[]),
            None
        );
    }

    #[test]
    fn the_source_walk_reaches_every_ranked_source_not_just_three() {
        // The walk used to stop after three attempts: a film whose first three
        // sources were dead and whose fourth worked was reported as unplayable.
        let results: Vec<_> = (1..=6)
            .map(|id| ranked_source(id, "magnet:?xt=urn:btih:example"))
            .collect();
        let mut rid = 1;
        let mut walked = vec![rid];
        while let WalkStep::Next { from, to } = walk_step(
            SourceFallback::WalkList,
            &dead_source(),
            Some(rid),
            Some(&results),
            std::time::Duration::from_secs(10),
        ) {
            assert_eq!(from, rid);
            walked.push(to);
            rid = to;
        }
        assert_eq!(walked, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn the_source_walk_only_goes_down_the_list_and_skips_empty_magnets() {
        let results = vec![
            ranked_source(1, "magnet:?xt=urn:btih:a"),
            ranked_source(2, ""),
            ranked_source(3, ""),
            ranked_source(4, "magnet:?xt=urn:btih:b"),
        ];
        assert_eq!(next_fallback_source(&results, 1), Some(4));
        // A deliberate pick of #4 is never "upgraded" back to #1.
        assert_eq!(next_fallback_source(&results, 4), None);
        assert_eq!(next_fallback_source(&[], 1), None);
    }

    /// 2026-10-04: a cam copy is never played unless it was picked by hand. The
    /// two cam names are real, from the recorded Project Hail Mary list.
    fn cam_list() -> Vec<crate::search::TorrentResult> {
        let named = |id: usize, title: &str| {
            let mut r = ranked_source(id, "magnet:?xt=urn:btih:a");
            r.title = title.into();
            r
        };
        vec![
            named(
                1,
                "Project.Hail.Mary.2026.1080p.WEB-DL.DDP5.1.Atmos.H.264-RDNYB.mkv",
            ),
            named(
                2,
                "Project.Hail.Mary.2026.1080p.BluRay.x264-ZoroSenpai_EniaHD.mkv",
            ),
            named(
                3,
                "Project.Hail.Mary.2026.1080p.TELESYNC.HC.x264-SyncUP.mkv",
            ),
            named(
                4,
                "Project.Hail.Mary.2026.1080p.CAMRip.Dublado.Official.mkv",
            ),
        ]
    }

    #[test]
    fn the_source_walk_never_lands_on_a_cam_copy_by_itself() {
        let results = cam_list();
        assert_eq!(next_fallback_source(&results, 1), Some(2));
        // The real sources are exhausted: the walk ends rather than play a cam.
        assert_eq!(next_fallback_source(&results, 2), None);
        // A walk that STARTED on a cam was asked for one, and may try the next.
        assert_eq!(next_fallback_source(&results, 3), Some(4));
    }

    #[test]
    fn a_marked_result_plays_only_when_it_was_asked_for_by_name() {
        // Result 5 is the real wrong-film release Torrentio listed under Street
        // Fighter (2026) on 2026-10-04; `other_year` is what the search marks it with.
        let mut results = cam_list();
        let mut other = ranked_source(5, "magnet:?xt=urn:btih:a");
        other.title = "Uliczny wojownik-Street Fighter 1994 [HLG HDR SDR] [1080p.BluRay.H264.AC3..5.1.AS76-FT] [Lektor PL] [Alusia].mkv".into();
        other.other_year = Some(1994);
        results.push(other);
        let search = crate::search::SearchResult {
            query: "project hail mary".into(),
            show: None,
            searching: None,
            error: None,
            torrent_available: true,
            results,
        };
        let play = |result_id: Option<usize>, allow_marked: Option<bool>| {
            let mut req: PlayRequest = serde_json::from_value(json!({})).unwrap();
            req.result_id = result_id;
            req.allow_marked = allow_marked;
            req
        };
        let refused = |req: &PlayRequest| refusal_for_marked(req, Some(&search));
        // "Play result 3" from any client that did not look at it: refused.
        assert_eq!(
            refused(&play(Some(3), None)).as_deref(),
            Some(NO_RELEASE_YET)
        );
        assert!(refused(&play(Some(3), Some(false))).is_some());
        // A release of a different film is refused too, and says which year.
        let why = refused(&play(Some(5), None)).expect("another film is not played");
        assert!(why.contains("1994"), "{why}");
        // A dub is refused the same way (2026-10-06), in its own words, and plays
        // on the same deliberate tap. Name from the live Babylon Berlin list.
        let mut dubbed = search.clone();
        let mut dub = ranked_source(6, "magnet:?xt=urn:btih:b");
        dub.title = "Babylon.Berlin.S05E01.1080p.Ru.Ultradox.mkv".into();
        dub.dub = Some(vec!["RU".into()]);
        dubbed.results.push(dub);
        let why = refusal_for_marked(&play(Some(6), None), Some(&dubbed)).expect("a dub");
        assert!(why.contains("a dub (RU)"), "{why}");
        // A release that says only DUBBED names no language, and none is invented.
        assert!(
            dub_refusal(&[]).contains("is a dub, not"),
            "{}",
            dub_refusal(&[])
        );
        assert_eq!(
            refusal_for_marked(&play(Some(6), Some(true)), Some(&dubbed)),
            None
        );
        // The walk steps over it: after the last real source there is nothing.
        assert_eq!(next_fallback_source(&dubbed.results, 2), None);
        // The marked row, tapped on purpose.
        assert_eq!(refused(&play(Some(3), Some(true))), None);
        assert_eq!(refused(&play(Some(5), Some(true))), None);
        // A real source is never judged, nor is a play that names no result.
        assert_eq!(refused(&play(Some(1), None)), None);
        assert_eq!(refused(&play(None, None)), None);
        assert_eq!(refusal_for_marked(&play(Some(3), None), None), None);
        // The wire form the remote sends for that deliberate tap, and the name the
        // field had for a few hours, which an already-open page may still send.
        for body in [
            json!({"result_id": 3, "allow_marked": true}),
            json!({"result_id": 3, "allow_cam": true}),
        ] {
            let wire: PlayRequest = serde_json::from_value(body).unwrap();
            assert_eq!(refused(&wire), None);
        }
        // The walk steps over the other film exactly as it steps over a cam.
        assert_eq!(next_fallback_source(&search.results, 2), None);
        // And a race may not hand a real pick over to a cam of the same resolution.
        let (real, cam) = (&search.results[0].title, &search.results[2].title);
        assert!(!crate::search::race_candidate_is_not_a_downgrade(cam, real));
        assert!(crate::search::race_candidate_is_not_a_downgrade(real, cam));
        assert!(crate::search::race_candidate_is_not_a_downgrade(
            &search.results[3].title,
            cam
        ));
    }

    #[test]
    fn the_source_walk_stops_for_everything_that_is_not_a_dead_source() {
        let results: Vec<_> = (1..=4)
            .map(|id| ranked_source(id, "magnet:?xt=urn:btih:example"))
            .collect();
        let soon = std::time::Duration::from_secs(10);
        let step = |fallback, failure: &Value, rid, results, elapsed| {
            walk_step(fallback, failure, rid, results, elapsed)
        };

        // A TV that is off fails the same way for every source.
        let tv_off = json!({"error": "Cast failed: connection refused"});
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &tv_off,
                Some(1),
                Some(&results[..]),
                soon
            ),
            WalkStep::GiveUp
        );
        // A boot-resume or a seek replays one known stream.
        assert_eq!(
            step(
                SourceFallback::None,
                &dead_source(),
                Some(1),
                Some(&results[..]),
                soon
            ),
            WalkStep::GiveUp
        );
        // A bare magnet has no list, and neither has a play without a search.
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &dead_source(),
                None,
                Some(&results[..]),
                soon
            ),
            WalkStep::GiveUp
        );
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &dead_source(),
                Some(1),
                None,
                soon
            ),
            WalkStep::GiveUp
        );
        // The end of the list.
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &dead_source(),
                Some(4),
                Some(&results[..]),
                soon
            ),
            WalkStep::GiveUp
        );
        // Time, the bound a viewer actually feels.
        let spent = std::time::Duration::from_secs(SOURCE_FALLBACK_BUDGET_SECS);
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &dead_source(),
                Some(1),
                Some(&results[..]),
                spent
            ),
            WalkStep::OutOfTime
        );
        // Out of time AND out of sources is reported as out of sources.
        assert_eq!(
            step(
                SourceFallback::WalkList,
                &dead_source(),
                Some(4),
                Some(&results[..]),
                spent
            ),
            WalkStep::GiveUp
        );
    }

    #[test]
    fn only_a_marked_source_failure_implicates_the_source() {
        let dead = dead_source();
        assert!(error_implicates_source(&dead));
        assert_eq!(dead["error"], "Torrent has no active seeds (0% after 12s)");
        assert!(!error_implicates_source(&json!({"error": "Cast failed"})));
        assert!(!error_implicates_source(&json!({"status": "streaming"})));
        assert!(!error_implicates_source(
            &json!({"error": "x", "source_failed": false})
        ));
    }

    #[test]
    fn only_a_play_that_reached_a_chromecast_has_a_load_to_withdraw() {
        assert_eq!(
            started_on_chromecast(
                &json!({"status": "streaming", "target": "chromecast:Example TV"})
            ),
            Some("Example TV".to_string())
        );
        assert_eq!(started_on_chromecast(&cancelled_play().0), None);
        assert_eq!(
            started_on_chromecast(
                &json!({"error": "Cast failed", "target": "chromecast:Example TV"})
            ),
            None
        );
        assert_eq!(
            started_on_chromecast(&json!({"status": "streaming", "target": "vlc:"})),
            None
        );
        assert_eq!(
            started_on_chromecast(&json!({"status": "streaming", "target": "chromecast:"})),
            None
        );
    }

    #[test]
    fn the_web_remote_announces_the_walk_and_has_no_three_source_cap() {
        let html = include_str!("../static/remote.html");
        assert!(
            !html.contains("skipped < 3"),
            "the VLC rotation must not go back to a fixed count of three"
        );
        // The loading panel renders the server's note, and the play result says
        // which source actually played.
        assert!(html.contains("S.now.note"));
        assert!(html.contains("r.fallback"));
    }

    #[test]
    fn nested_season_pack_preserves_episode_and_completeness_gates() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("Example.Show.S01-S05.1080p.WEB-DL.x265");
        let season = pack.join("Season 02");
        std::fs::create_dir_all(&season).unwrap();
        // Small real blocks plus a completion marker exercise the existing
        // marker path without writing hundreds of MB of fixture data.
        std::fs::write(pack.join(".spela_done"), b"").unwrap();
        let wanted = season.join("Example.Show.S02E06.1080p.mkv");
        std::fs::write(&wanted, [1u8; 4096]).unwrap();
        std::fs::write(season.join("Example.Show.S02E05.1080p.mkv"), [2u8; 4096]).unwrap();
        let partial = season.join("Example.Show.S02E07.1080p.mkv");
        crate::platform::sparse_len(&std::fs::File::create(&partial).unwrap(), 200 * 1024 * 1024)
            .unwrap();
        let empty = HashSet::new();
        assert_eq!(
            find_local_bypass_match(root.path(), "Example Show S02E06", Some("1080p"), 0, &empty),
            Some(wanted.clone())
        );
        assert!(find_local_bypass_match(
            root.path(),
            "Example Show S02E07",
            Some("1080p"),
            0,
            &empty
        )
        .is_none());
        assert!(find_local_bypass_match(
            root.path(),
            "Example Show S03E06",
            Some("1080p"),
            0,
            &empty
        )
        .is_none());
        assert!(find_local_bypass_match(
            root.path(),
            "Example Show S02E06",
            Some("2160p"),
            0,
            &empty
        )
        .is_none());
        let corrupt = HashSet::from([wanted.to_string_lossy().to_string()]);
        assert!(find_local_bypass_match(
            root.path(),
            "Example Show S02E06",
            Some("1080p"),
            0,
            &corrupt
        )
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn nested_season_pack_never_follows_symlinked_directories() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let pack = root.path().join("Example.Show.S01-S05.1080p");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join(".spela_done"), b"").unwrap();
        std::fs::write(outside.path().join("Example.Show.S02E06.mkv"), [1u8; 4096]).unwrap();
        std::os::unix::fs::symlink(outside.path(), pack.join("Season 02")).unwrap();
        assert!(find_local_bypass_match(
            root.path(),
            "Example Show S02E06",
            Some("1080p"),
            0,
            &HashSet::new()
        )
        .is_none());
    }

    // Infohashes copied verbatim from a real Torrentio response for Silo
    // S01E01 / S03E10 rather than invented, per the fixtures-from-reality rule.
    const KITSUNE: &str = "a797a83f999dc1d03261c994208ccc189b4e2456";
    const OTHER: &str = "b1c2d3e4f5a6978800112233445566778899aabb";

    fn aged(pairs: &[(&str, u64)]) -> Vec<(String, std::time::Duration)> {
        pairs
            .iter()
            .map(|(k, s)| (k.to_string(), std::time::Duration::from_secs(*s)))
            .collect()
    }

    #[test]
    fn a_pin_store_under_its_cap_evicts_nothing() {
        let ages = aged(&[("a", 10), ("b", 5)]);
        assert!(pins_to_evict(&ages, 8).is_empty());
    }

    #[test]
    fn a_full_pin_store_drops_the_least_recently_used() {
        // Exactly at the cap: one must go to make room, and it is the one whose
        // last use is furthest back — never the play still being waited on.
        let ages = aged(&[("old", 900), ("mid", 60), ("fresh", 1)]);
        assert_eq!(pins_to_evict(&ages, 3), vec!["old".to_string()]);
    }

    #[test]
    fn an_over_full_pin_store_drops_enough_to_fit_one_more() {
        let ages = aged(&[("a", 900), ("b", 800), ("c", 5), ("d", 1)]);
        let out = pins_to_evict(&ages, 3);
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn the_hour_long_wait_survives_every_eviction_round() {
        // The property that matters: a pin touched on every readiness poll reads
        // as age ~0 however long the wait has run, so it is always the LAST
        // candidate. A pin keyed on creation time would evict the very play the
        // store exists to protect.
        let ages = aged(&[("waiting", 0), ("a", 500), ("b", 400), ("c", 300)]);
        assert!(!pins_to_evict(&ages, 2).contains(&"waiting".to_string()));
    }

    #[test]
    fn a_rotation_target_keeps_the_list_it_was_ranked_in_after_another_search() {
        // 2026-11-16: Search Party's first source was pinned, a Furious search then
        // replaced last_search, and the rotation's SECOND Search Party source met
        // the Furious list and VLC opened Furious. Pinning every release of the
        // list at the first poll is what keeps the second source's list its own.
        let mk = |q: &str, ids: &[(&str, u32)]| {
            let mut results = Vec::new();
            for (n, (ih, _)) in ids.iter().enumerate() {
                let mut r = ranked_source(n + 1, "magnet:?xt=urn:btih:a");
                r.info_hash = (*ih).to_string();
                r.file_index = Some(0);
                results.push(r);
            }
            crate::search::SearchResult {
                query: q.into(),
                show: None,
                searching: None,
                error: None,
                torrent_available: true,
                results,
            }
        };
        let party = mk("search party s05e02", &[("5f8deb5c", 0), ("594b7a8e", 0)]);
        let furious = mk(
            "furious",
            &[("aaaaaaaa", 0), ("bbbbbbbb", 0), ("cccccccc", 0)],
        );
        let mut pins = HashMap::new();
        assert_eq!(pin_every_release(&mut pins, 1, &party), 2);
        // The Furious search comes later and pins its own, without touching Party's.
        assert_eq!(pin_every_release(&mut pins, 2, &furious), 3);
        let second = vlc_pin_key("594b7a8e", Some(0));
        let (_, group, list) = pins.get(&second).expect("the second source is pinned");
        assert_eq!(*group, 1);
        assert_eq!(list.query, "search party s05e02");
        // A release already pinned keeps the copy it has.
        assert_eq!(pin_every_release(&mut pins, 3, &party), 0);
    }

    // These five were written against `pick_id_for_infohash`, which matched on
    // the TORRENT. Superseded in place 2026-09-28 rather than deleted: the cases
    // are still right, and what changed is that identity now includes the FILE.
    // A season pack is one torrent holding a season, so hash-only matching
    // resolved every episode of it to whichever came first.
    const NO_FILE: Option<u32> = None;

    #[test]
    fn pin_keeps_the_id_when_it_still_names_the_same_release() {
        let rows = [(1usize, KITSUNE, NO_FILE), (2usize, OTHER, NO_FILE)];
        assert_eq!(
            pick_id_for_file(&rows, 1, KITSUNE, NO_FILE),
            PinOutcome::Unchanged
        );
    }

    #[test]
    fn a_season_pack_resolves_to_the_episode_asked_for_not_the_first_one() {
        // The 2026-09-28 case, and the whole reason identity gained a file half.
        // Search Party S01E05 and S01E06 are files 4 and 5 of ONE pack torrent,
        // so both results carry infohash 37800d0e…; asking for file 5 must never
        // answer with file 4.
        let rows = [(1usize, KITSUNE, Some(4)), (2usize, KITSUNE, Some(5))];
        assert_eq!(
            pick_id_for_file(&rows, 2, KITSUNE, Some(5)),
            PinOutcome::Unchanged
        );
        assert_eq!(
            pick_id_for_file(&rows, 9, KITSUNE, Some(5)),
            PinOutcome::Remapped(2)
        );
        // And the episode already watched is still reachable on its own index.
        assert_eq!(
            pick_id_for_file(&rows, 9, KITSUNE, Some(4)),
            PinOutcome::Remapped(1)
        );
    }

    #[test]
    fn a_file_index_that_is_gone_is_absent_rather_than_the_wrong_episode() {
        // Refusing is the safe direction: the caller keeps its positional id and
        // logs, where guessing a sibling file plays the wrong episode silently.
        let rows = [(1usize, KITSUNE, Some(4))];
        assert_eq!(
            pick_id_for_file(&rows, 1, KITSUNE, Some(5)),
            PinOutcome::Absent
        );
    }

    #[test]
    fn a_caller_without_a_file_index_still_matches_on_the_torrent() {
        // An older VLC replaying a stored URL sends only `ih`. That is exactly
        // the single-file case it came from, so hash-only matching stays right
        // there and is no worse than it ever was.
        let rows = [(3usize, KITSUNE, Some(2))];
        assert_eq!(
            pick_id_for_file(&rows, 9, KITSUNE, NO_FILE),
            PinOutcome::Remapped(3)
        );
    }

    #[test]
    fn the_pin_key_separates_two_files_of_one_torrent() {
        assert_ne!(vlc_pin_key(KITSUNE, Some(4)), vlc_pin_key(KITSUNE, Some(5)));
        // A whole-torrent request is its own thing, never file 0's neighbour.
        assert_ne!(vlc_pin_key(KITSUNE, None), vlc_pin_key(KITSUNE, Some(0)));
        // Case in an infohash is not meaningful, so it must not split the key.
        assert_eq!(
            vlc_pin_key(&KITSUNE.to_uppercase(), Some(4)),
            vlc_pin_key(KITSUNE, Some(4))
        );
    }

    #[test]
    fn pin_follows_the_release_when_a_search_reorders_it() {
        // The 2026-09-04 case: a search run mid-stream moved the playing release
        // from id 4 to a different slot, and the live VLC URL still said 4.
        let rows = [
            (1usize, OTHER, NO_FILE),
            (4usize, "ffffffff", NO_FILE),
            (7usize, KITSUNE, NO_FILE),
        ];
        assert_eq!(
            pick_id_for_file(&rows, 4, KITSUNE, NO_FILE),
            PinOutcome::Remapped(7)
        );
    }

    #[test]
    fn pin_is_case_insensitive_since_infohash_case_is_not_meaningful() {
        let rows = [(3usize, KITSUNE, NO_FILE)];
        assert_eq!(
            pick_id_for_file(&rows, 9, &KITSUNE.to_uppercase(), NO_FILE),
            PinOutcome::Remapped(3)
        );
    }

    #[test]
    fn pin_reports_absent_rather_than_guessing_when_the_release_is_gone() {
        // A wholly different search. Guessing here would be worse than the old
        // positional behaviour; the caller keeps the id and logs.
        let rows = [(1usize, OTHER, NO_FILE)];
        assert_eq!(
            pick_id_for_file(&rows, 1, KITSUNE, NO_FILE),
            PinOutcome::Absent
        );
    }

    #[test]
    fn pin_on_an_empty_search_is_absent_not_a_panic() {
        assert_eq!(
            pick_id_for_file(&[], 1, KITSUNE, NO_FILE),
            PinOutcome::Absent
        );
    }

    // ---- v3.22 (2026-08-04): Continue-dedup + Tier B boot-resume + seen-seasons ----

    fn ip(imdb: &str, show: &str, s: Option<u32>, e: Option<u32>, pos: f64) -> InProgressEntry {
        InProgressEntry {
            key: format!("{imdb}_s{:02}e{:02}", s.unwrap_or(0), e.unwrap_or(0)),
            title: match (s, e) {
                (Some(s), Some(e)) => format!("{show} S{s:02}E{e:02}"),
                _ => show.to_string(),
            },
            show: Some(show.to_string()),
            imdb_id: Some(imdb.to_string()),
            season: s,
            episode: e,
            position: pos,
            duration: Some(2866.0),
            poster_url: None,
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn the_start_page_puts_the_series_watched_last_first() {
        let mut app = AppState::default();
        let id = |s: &str| Some(s.to_string());
        app.mark_watched_auto(id("tt1"), "Pachinko S01E06".into());
        app.mark_watched_auto(id("tt2"), "Search Party S05E03".into());
        app.mark_watched_seed(id("tt3"), "Andor S01E01".into());
        app.save_position_smart(id("tt4"), Some("Ahsoka S01E06".into()), 600.0, Some(2400.0));
        let day = |n: i64| chrono::Utc::now() - chrono::Duration::days(n);
        for w in app.watched.iter_mut() {
            w.watched_at = if w.title.contains("Pachinko") {
                day(90)
            } else {
                day(5)
            };
            if w.seed {
                w.watched_at = day(0);
            }
        }
        let row = |t: &str, i: &str| json!({"title": t, "last_watched": app.last_watched_at(Some(i), t).map(|d| d.timestamp())});
        let mut shows = vec![
            row("Pachinko", "tt1"),
            row("Andor", "tt3"),
            row("Never Started", "tt9"),
            row("Search Party", "tt2"),
            row("Ahsoka", "tt4"),
        ];
        most_recently_watched_first(&mut shows);
        let order: Vec<_> = shows.iter().map(|s| s["title"].as_str().unwrap()).collect();
        // Andor's only row is the migration's baseline, so it counts as never watched here.
        assert_eq!(
            order,
            [
                "Ahsoka",
                "Search Party",
                "Pachinko",
                "Andor",
                "Never Started"
            ]
        );
    }

    #[test]
    fn show_progress_follows_the_episodes_and_not_a_whole_show_mark() {
        let id = Some("tt13622776");
        let own = || id.map(String::from);
        let seasons = [(0, 3), (1, 8), (2, 8)];
        let at = |app: &AppState, shown| {
            show_progress(app, id, "Ahsoka", Some(shown), Some((1, 8)), &seasons, &[])
        };
        let mut app = AppState::default();
        // Never started: nothing to continue.
        let p = at(&app, (1, 1));
        assert!(p.next.is_none() && p.resume.is_none() && !p.episode_watched);

        app.mark_watched_auto(own(), "Ahsoka S01E03".into());
        app.mark_watched_auto(own(), "Ahsoka".into());
        let p = at(&app, (1, 4));
        assert_eq!(p.next, Some((1, 4)));
        assert!(p.whole_show && !p.episode_watched);

        app.mark_watched_auto(own(), "Ahsoka S01E04".into());
        let p = at(&app, (1, 4));
        assert_eq!(p.next, Some((1, 5)));
        assert!(p.episode_watched);

        // An unfinished episode counts only past the furthest watched one.
        app.save_position_smart(own(), Some("Ahsoka S01E02".into()), 600.0, Some(2400.0));
        assert!(at(&app, (1, 4)).resume.is_none());
        app.save_position_smart(own(), Some("Ahsoka S01E05".into()), 600.0, Some(2400.0));
        assert_eq!(at(&app, (1, 4)).resume, Some(((1, 5), Some(25))));

        // Caught up: the second season has not aired, so nothing is next.
        app.mark_watched_auto(own(), "Ahsoka S01E08".into());
        let p = at(&app, (1, 8));
        assert!(p.next.is_none() && p.resume.is_none());
    }

    #[test]
    fn continue_hides_completed_episode_aliases_without_hiding_next_episode() {
        let mut app = AppState::default();
        app.mark_watched(
            "tt_old_s01e04",
            Some("tt_old".into()),
            Some("Example Show S01E04".into()),
        );
        let mut entry = ip("tt_correct", "Example Show", Some(1), Some(4), 2400.0);
        entry.title = "Example Show S01E04".into();
        assert!(continue_entry_is_watched(&app, &entry));
        entry.title = "Example Show S01E05".into();
        entry.episode = Some(5);
        assert!(!continue_entry_is_watched(&app, &entry));
    }

    #[test]
    fn dedup_continue_keeps_furthest_episode_silo_regression() {
        // The 2026-08-04 bug: a stray in-progress entry for the already-watched Silo
        // S01E01 (written from a transient wrong /status.title) shadowed the real
        // S03E04 on Continue because it was newer. Dedup must keep only S03E04.
        let out = dedup_continue_furthest(vec![
            ip("tt14688458", "Silo", Some(3), Some(4), 1549.0),
            ip("tt14688458", "Silo", Some(1), Some(1), 1542.0),
        ]);
        assert_eq!(
            out.len(),
            1,
            "the lower already-watched episode must be dropped"
        );
        assert_eq!((out[0].season, out[0].episode), (Some(3), Some(4)));
    }

    #[test]
    fn dedup_continue_retains_distinct_shows_and_movies() {
        let movie = |t: &str, id: &str| InProgressEntry {
            key: id.into(),
            title: t.into(),
            show: Some(t.into()),
            imdb_id: Some(id.into()),
            season: None,
            episode: None,
            position: 10.0,
            duration: Some(9000.0),
            poster_url: None,
            updated_at: Utc::now(),
        };
        let out = dedup_continue_furthest(vec![
            ip("tt14688458", "Silo", Some(3), Some(4), 100.0),
            ip("tt_fargo", "Fargo", Some(1), Some(7), 100.0),
            movie("Dune", "ttdune"),
            movie("Sinners", "ttsinners"),
        ]);
        assert_eq!(
            out.len(),
            4,
            "distinct shows + distinct movies all retained"
        );
    }

    #[test]
    fn dedup_continue_dedups_by_cleaned_title_when_no_imdb() {
        let mk = |s: u32, e: u32| InProgressEntry {
            key: format!("k{s}{e}"),
            title: format!("The Bear S{s:02}E{e:02}"),
            show: Some("The Bear".into()),
            imdb_id: None,
            season: Some(s),
            episode: Some(e),
            position: 1.0,
            duration: Some(1500.0),
            poster_url: None,
            updated_at: Utc::now(),
        };
        let out = dedup_continue_furthest(vec![mk(2, 3), mk(4, 1), mk(1, 8)]);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].season, out[0].episode), (Some(4), Some(1)));
    }

    fn cs_cast(target: &str, magnet: &str, started: chrono::DateTime<Utc>) -> CurrentStream {
        CurrentStream {
            magnet: magnet.into(),
            title: "Silo S03E04".into(),
            show: Some("Silo".into()),
            season: Some(3),
            episode: Some(4),
            imdb_id: Some("tt14688458".into()),
            target: target.into(),
            url: "http://x/hls/master.m3u8".into(),
            started_at: started,
            pid: 5,
            has_subtitles: true,
            subtitle_lang: Some("eng".into()),
            duration: Some(2866.0),
            quality: Some("1080p".into()),
            size: Some("2 GB".into()),
            poster_url: Some("http://p/x.jpg".into()),
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        }
    }

    #[test]
    fn boot_resume_recent_chromecast_returns_device() {
        let now = Utc::now();
        let prev = cs_cast(
            "chromecast:Bedroom TV",
            "magnet:?xt=1",
            now - chrono::Duration::minutes(5),
        );
        assert_eq!(
            boot_resume_device(&prev, now, false),
            Some("Bedroom TV".to_string())
        );
    }

    #[test]
    fn boot_resume_skips_non_chromecast_targets() {
        let now = Utc::now();
        for target in [
            "vlc:this Mac",
            "vlc",
            "chromecast:",
            "phone:x",
            "shannon:tv",
            "",
        ] {
            let prev = cs_cast(target, "magnet:?xt=1", now - chrono::Duration::minutes(1));
            assert_eq!(
                boot_resume_device(&prev, now, false),
                None,
                "target {target:?} must not resume"
            );
        }
    }

    #[test]
    fn boot_resume_skips_stale_flagged_nomagnet_and_future() {
        let now = Utc::now();
        let stale = cs_cast(
            "chromecast:TV",
            "magnet:?xt=1",
            now - chrono::Duration::minutes(200),
        );
        assert_eq!(
            boot_resume_device(&stale, now, false),
            None,
            "stale (>3h) skipped"
        );
        let recent = cs_cast(
            "chromecast:TV",
            "magnet:?xt=1",
            now - chrono::Duration::minutes(2),
        );
        assert_eq!(
            boot_resume_device(&recent, now, true),
            None,
            "SPELA_NO_RESUME skips"
        );
        let nomagnet = cs_cast("chromecast:TV", "", now - chrono::Duration::minutes(2));
        assert_eq!(
            boot_resume_device(&nomagnet, now, false),
            None,
            "empty magnet skipped"
        );
        let future = cs_cast(
            "chromecast:TV",
            "magnet:?xt=1",
            now + chrono::Duration::minutes(5),
        );
        assert_eq!(
            boot_resume_device(&future, now, false),
            None,
            "future timestamp (clock skew) skipped"
        );
    }

    #[test]
    fn unseen_after_skips_seen_seasons_fargo() {
        // Fargo S1..S5; seen S2-S5 but NOT S1 → only S1's 10 episodes are "new".
        let seasons = [(1, 10), (2, 10), (3, 10), (4, 11), (5, 10)];
        assert_eq!(unseen_after((0, 0), (5, 10), &seasons, &[2, 3, 4, 5]), 10);
    }

    #[test]
    fn unseen_after_excludes_specials_and_respects_hwm() {
        let seasons = [(0, 3), (1, 8), (2, 8)]; // S0 = specials, always excluded
        assert_eq!(unseen_after((1, 8), (2, 8), &seasons, &[]), 8);
        assert_eq!(
            unseen_after((2, 8), (2, 8), &seasons, &[]),
            0,
            "caught up → 0 new"
        );
    }

    #[test]
    fn next_unwatched_skipping_returns_first_unseen_episode() {
        let seasons = [(1, 10), (2, 10), (3, 10)];
        assert_eq!(
            next_unwatched_skipping((0, 0), (3, 10), &seasons, &[2]),
            Some((1, 1))
        );
        assert_eq!(
            next_unwatched_skipping((0, 0), (3, 10), &seasons, &[1, 2]),
            Some((3, 1))
        );
        assert_eq!(
            next_unwatched_skipping((0, 0), (3, 10), &seasons, &[1, 2, 3]),
            None
        );
    }

    // --- 2026-07-13: HEVC master CODECS normalization (Chrome rejects .B01 tail) ---

    #[test]
    fn normalize_strips_hevc_constraint_flags_tail() {
        // ffmpeg's real 4K HEVC master (the exact string Chrome MSE rejected).
        let inp = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH=211200,RESOLUTION=3840x1920,CODECS=\"hvc1.2.4.L150.B01,mp4a.40.2\"\nplaylist.m3u8\n";
        let out = normalize_hls_master_codecs(inp);
        assert!(
            out.contains("CODECS=\"hvc1.2.4.L150,mp4a.40.2\""),
            "expected stripped HEVC codec, got: {out}"
        );
        assert!(!out.contains("B01"), "constraint-flags tail must be gone");
    }

    #[test]
    fn normalize_leaves_h264_and_hevc_without_flags_untouched() {
        // H.264 master (standard transcode path) is unchanged.
        let avc = "#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\nplaylist.m3u8\n";
        assert!(normalize_hls_master_codecs(avc).contains("avc1.640028,mp4a.40.2"));
        // HEVC already without a constraint tail: left as-is.
        let clean = "#EXT-X-STREAM-INF:CODECS=\"hvc1.2.4.L150,mp4a.40.2\"\nplaylist.m3u8\n";
        assert!(normalize_hls_master_codecs(clean).contains("hvc1.2.4.L150,mp4a.40.2"));
    }

    // --- 2026-07-06: source racing (local, no debrid) ---

    #[test]
    fn race_gate_fires_only_on_weak_swarm_with_alternatives() {
        // Enabled + weak swarm (< threshold) + ≥2 candidates → race.
        assert!(should_race_sources(true, 40, 100, 2));
        // Healthy swarm (≥ threshold) → no race, even with alternatives.
        assert!(!should_race_sources(true, 150, 100, 3));
        // Weak swarm but only one candidate → nothing to race.
        assert!(!should_race_sources(true, 10, 100, 1));
        // Disabled → never race.
        assert!(!should_race_sources(false, 0, 100, 5));
        // Boundary: seeds == threshold is NOT weak (strict <).
        assert!(!should_race_sources(true, 100, 100, 2));
    }

    // --- 2026-07-07: scrubber live-position vs resume-HWM (Spider-Noir snap-back) ---
    #[test]
    fn scrubber_prefers_live_position_only_for_the_matching_stream() {
        let live = LivePosition {
            title: "Spider-Noir S01E02".into(),
            abs_secs: 1375.0,
            dur: 0.0,
            stalled: false,
            gone: false,
            video_resolution: None,
            video_codec: None,
        };
        // Backward seek to 1375 on the SAME stream → live wins (would snap to
        // the 1575 HWM without this).
        assert_eq!(
            scrubber_live_position(Some(&live), Some("Spider-Noir S01E02")),
            Some(1375.0)
        );
        // Different stream queried → do NOT leak the old live position; caller
        // falls back to that stream's own HWM.
        assert_eq!(
            scrubber_live_position(Some(&live), Some("The Boys S05E06")),
            None
        );
        // No live cell (fresh/stopped) → fall back to HWM.
        assert_eq!(
            scrubber_live_position(None, Some("Spider-Noir S01E02")),
            None
        );
    }

    // --- May 19, 2026: My-Library tap-to-play regression ---
    // do_play's magnet gate used to fire BEFORE the local-library /
    // remote-origin bridge scan, so every title-only My-Library tap
    // (`{title,target}`, no magnet — exactly AC-3.3) died with
    // "Missing magnet" before serve-library was ever consulted. The
    // magnet is now required only at the torrent fallback; these pin
    // the caller-facing contract of that deferred requirement.

    #[test]
    fn magnet_required_error_is_library_aware_when_title_present() {
        let msg = magnet_required_error(true);
        assert!(
            !msg.contains("Missing magnet"),
            "a title-only library tap that matched no source must NOT show the \
             torrent-centric 'Missing magnet' message — got: {msg}"
        );
        assert!(
            msg.to_lowercase().contains("library") || msg.to_lowercase().contains("source"),
            "library-miss message must explain no playable source was found — got: {msg}"
        );
    }

    #[test]
    fn magnet_required_error_keeps_classic_guidance_without_title() {
        // Raw `/play` with neither magnet nor result_id nor title:
        // the original CLI-oriented guidance is still the right help.
        let msg = magnet_required_error(false);
        assert!(msg.contains("Missing magnet"));
        assert!(msg.contains("spela play <N>"));
    }

    // --- May 19, 2026: Slice 2 — seek past frontier re-transcodes ---
    // replay_request_from_current rebuilds a PlayRequest that replays the
    // CURRENT stream from absolute N. Library plays (magnet "") MUST map
    // back to None so do_play takes the v3.7.1 title-bridge path (not the
    // magnet/torrent path); target "<kind>:<name>" must split on first ':'.
    fn _cs_fixture(magnet: &str, target: &str) -> CurrentStream {
        CurrentStream {
            magnet: magnet.into(),
            title: "Grosse.Pointe.Blank.1997.1080p".into(),
            show: None,
            season: None,
            episode: None,
            imdb_id: Some("tt0119229".into()),
            target: target.into(),
            url: "http://x/hls/master.m3u8".into(),
            started_at: Utc::now(),
            pid: 0,
            has_subtitles: true,
            subtitle_lang: Some("eng".into()),
            duration: Some(6443.0),
            quality: Some("1080p".into()),
            size: None,
            poster_url: Some("https://image.tmdb.org/x.jpg".into()),
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: true,
            cache_key: None,
        }
    }

    #[test]
    fn replay_request_library_play_drops_empty_magnet_to_none() {
        let r = replay_request_from_current(&_cs_fixture("", "chromecast:Bedroom TV"), 2240.0);
        assert_eq!(
            r.magnet, None,
            "empty magnet (library/bypass) must become None so do_play takes the title-bridge path"
        );
        assert_eq!(r.title.as_deref(), Some("Grosse.Pointe.Blank.1997.1080p"));
        assert_eq!(r.seek_to, Some(2240.0));
        assert_eq!(r.target.as_deref(), Some("chromecast"));
        assert_eq!(r.cast_name.as_deref(), Some("Bedroom TV"));
        assert_eq!(r.imdb_id.as_deref(), Some("tt0119229"));
        assert_eq!(
            r.poster_url.as_deref(),
            Some("https://image.tmdb.org/x.jpg")
        );
    }

    #[test]
    fn replay_request_torrent_play_keeps_magnet() {
        let r = replay_request_from_current(
            &_cs_fixture("magnet:?xt=urn:btih:abc", "chromecast:Vrum"),
            10.0,
        );
        assert_eq!(r.magnet.as_deref(), Some("magnet:?xt=urn:btih:abc"));
        assert_eq!(r.cast_name.as_deref(), Some("Vrum"));
        assert_eq!(r.seek_to, Some(10.0));
    }

    #[test]
    fn replay_request_target_without_colon_is_kind_only() {
        let r = replay_request_from_current(&_cs_fixture("", "vlc"), 0.0);
        assert_eq!(r.target.as_deref(), Some("vlc"));
        assert_eq!(r.cast_name, None);
    }

    #[test]
    fn the_renderer_target_is_offered_only_when_configured() {
        let mut config = Config::default();
        assert!(renderer_target(&config).is_null());
        config.renderer_watch_url = Some(String::new());
        assert!(renderer_target(&config).is_null());
        config.renderer_watch_url = Some("http://192.168.1.30:8080/watch".into());
        config.renderer_name = "Kitchen TV".into();
        assert_eq!(renderer_target(&config)["name"], "Kitchen TV");
    }

    #[test]
    fn the_renderer_target_answers_to_both_names() {
        assert!(is_renderer_target(Some("renderer")));
        assert!(is_renderer_target(Some("shannon")));
        assert!(!is_renderer_target(Some("vlc")));
        assert!(!is_renderer_target(None));
    }

    // --- 2026-06-09: target=renderer dispatch body shape ---
    // Pins the contract that spela-local sees, so the library-bypass
    // signal can never regress to "always falls through to /search".

    #[test]
    fn renderer_dispatch_no_magnet_signals_library_bypass() {
        // The canonical kiosk-library-tile-tap shape: title only, no magnet.
        // Must carry `library:true` so spela-local takes the library branch
        // and skips its /search round-trip.
        let body = build_renderer_dispatch_body("Spring (2014).mkv", None, None);
        assert_eq!(body["title"], "Spring (2014).mkv");
        assert_eq!(body["library"], true);
        assert!(body.get("magnet").is_none(), "no magnet on library tap");
        assert!(body.get("file_index").is_none());
    }

    #[test]
    fn renderer_dispatch_with_magnet_omits_library_signal() {
        // Web-remote search-based play: magnet supplied by the server
        // last_search resolution. Must NOT carry `library:true` —
        // spela-local must take the direct-play branch, not library.
        let body =
            build_renderer_dispatch_body("The Boys S05E07", Some("magnet:?xt=urn:btih:abc"), None);
        assert_eq!(body["title"], "The Boys S05E07");
        assert_eq!(body["magnet"], "magnet:?xt=urn:btih:abc");
        assert!(
            body.get("library").is_none(),
            "magnet path must not also signal library — would confuse spela-local precedence"
        );
    }

    #[test]
    fn renderer_dispatch_with_magnet_and_file_index() {
        // Multi-file torrent: magnet + file_index passthrough.
        let body =
            build_renderer_dispatch_body("Pack Release", Some("magnet:?xt=urn:btih:def"), Some(3));
        assert_eq!(body["title"], "Pack Release");
        assert_eq!(body["magnet"], "magnet:?xt=urn:btih:def");
        assert_eq!(body["file_index"], 3);
        assert!(body.get("library").is_none());
    }

    #[test]
    fn renderer_dispatch_empty_string_magnet_treated_as_no_magnet() {
        // Defensive: a caller that passes `Some("")` (e.g. a JSON
        // payload with `magnet: ""`) gets the same library-bypass
        // treatment as `None`. Prevents an empty-magnet from sneaking
        // through as "supplied" and triggering spela-local's direct-play
        // branch with a useless empty magnet.
        let body = build_renderer_dispatch_body("Some Title", Some(""), None);
        assert_eq!(body["library"], true);
        assert!(body.get("magnet").is_none());
    }

    // --- Input validation (Apr 30, 2026 — security audit cluster) ---

    #[test]
    fn chromecast_always_uses_hls_even_for_compatible_remote_media() {
        assert!(should_use_hls_for_playback(
            "chromecast",
            false,
            false,
            false,
            false,
            false,
        ));
    }

    #[test]
    fn the_page_in_a_browser_always_gets_the_stream_it_opens() {
        assert!(should_use_hls_for_playback(
            "phone", false, false, false, false, false,
        ));
    }

    #[test]
    fn a_conversion_has_ended_when_every_variant_says_so() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!converted_to_the_end(dir.path()), "nothing written yet");
        let open = "#EXTM3U\n#EXTINF:6,\nseg_0_00000.ts\n";
        let closed = format!("{open}#EXT-X-ENDLIST\n");
        std::fs::write(dir.path().join("stream_0.m3u8"), &closed).unwrap();
        std::fs::write(dir.path().join("stream_1.m3u8"), open).unwrap();
        assert!(
            !converted_to_the_end(dir.path()),
            "one is still being written"
        );
        std::fs::write(dir.path().join("stream_1.m3u8"), &closed).unwrap();
        assert!(converted_to_the_end(dir.path()));
    }

    #[test]
    fn non_chromecast_compatible_remote_media_can_stay_direct() {
        assert!(!should_use_hls_for_playback(
            "vlc", false, false, false, false, false,
        ));
    }

    #[test]
    fn non_chromecast_processing_reasons_still_force_hls() {
        assert!(should_use_hls_for_playback(
            "vlc", false, true, false, false, false,
        ));
        assert!(should_use_hls_for_playback(
            "vlc", false, false, false, true, false,
        ));
    }

    #[test]
    fn chromecast_local_bypass_waits_for_completed_hls_before_cast() {
        assert!(should_wait_for_complete_hls_before_cast("chromecast", true));
    }

    #[test]
    fn remote_or_non_chromecast_targets_keep_fast_start_behavior() {
        assert!(!should_wait_for_complete_hls_before_cast(
            "chromecast",
            false
        ));
        assert!(!should_wait_for_complete_hls_before_cast("vlc", true));
    }

    #[test]
    fn parse_size_to_bytes_handles_known_units() {
        assert_eq!(parse_size_to_bytes("4.6 GB"), Some(4_939_212_390)); // 4.6 * 1024^3
        assert_eq!(parse_size_to_bytes("100 MB"), Some(104_857_600));
        assert_eq!(parse_size_to_bytes("500 KB"), Some(512_000));
    }

    #[test]
    fn parse_size_to_bytes_handles_tb_suffix_post_l2_fix() {
        // L2 fix: unknown units returned 1-byte multiplier; TB was unsupported.
        // Now explicitly handled. 1.5 * 1024^4 (rounded down by f64->u64).
        let v = parse_size_to_bytes("1.5 TB").unwrap();
        // Allow ±1 LSB tolerance for f64 rounding.
        let expected = 1.5 * 1024_f64.powi(4);
        assert!(
            (v as f64 - expected).abs() < 2.0,
            "got {}, expected ~{}",
            v,
            expected
        );
    }

    #[test]
    fn parse_size_to_bytes_returns_none_on_unknown_unit_post_l2_fix() {
        // L2 fix pin: pre-fix this returned `Some((1.5 * 1.0) as u64) = Some(1)`,
        // silently breaking Local Bypass size matching. Post-fix returns None.
        assert_eq!(parse_size_to_bytes("1.5 PB"), None);
        assert_eq!(parse_size_to_bytes("4.6 garbage"), None);
        assert_eq!(parse_size_to_bytes("3.2 ZB"), None);
    }

    #[test]
    fn parse_size_to_bytes_returns_none_on_malformed() {
        assert_eq!(parse_size_to_bytes(""), None);
        assert_eq!(parse_size_to_bytes("abc"), None);
        assert_eq!(parse_size_to_bytes("4.6"), None); // missing unit
        assert_eq!(parse_size_to_bytes("GB 4.6"), None); // wrong order
    }

    // --- cast_health_monitor sub-decisions (Apr 30, 2026 RGR) ---
    //
    // Three pure helpers extracted from cast_health_monitor's per-poll
    // loop. Each pins an incident-class constant that was previously
    // load-bearing magic-number-in-code with no regression test.

    #[test]
    fn evaluate_buffering_transient_under_threshold() {
        // Apr 18: "BUFFERING is transient" — under threshold, just wait.
        let d = evaluate_buffering_state(15, 200, FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS, 60);
        assert_eq!(d, BufferingDecision::Transient);
    }

    #[test]
    fn evaluate_buffering_escalates_when_stalled_mid_stream() {
        // Fast-start Chromecast path gets less patience now that ABR and
        // deeper prebuffer are in place.
        let d = evaluate_buffering_state(
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            200,
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            60,
        );
        assert_eq!(d, BufferingDecision::EscalateToCleanup);
    }

    #[test]
    fn evaluate_buffering_in_startup_window_does_not_escalate() {
        // Apr 29 PM refinement: threshold+ BUFFERING during the first 60s of
        // playback is a legitimate cold-start cost. Don't escalate
        // (recast wouldn't fire anyway), reset and wait.
        let d = evaluate_buffering_state(
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            30,
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            60,
        );
        assert_eq!(d, BufferingDecision::InStartupWindow);
    }

    #[test]
    fn evaluate_buffering_at_exactly_thresholds_escalates() {
        // Boundary: stream_age == min_stream_age (exactly past startup
        // window) and buffering == max_buffering. The >= comparisons
        // mean this is the first ESCALATE moment.
        let d = evaluate_buffering_state(
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            60,
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS,
            60,
        );
        assert_eq!(d, BufferingDecision::EscalateToCleanup);
    }

    #[test]
    fn prepared_hls_chromecast_uses_tighter_buffering_timeout() {
        let current = CurrentStream {
            magnet: "magnet:?xt=urn:btih:abc".into(),
            title: "Episode".into(),
            show: None,
            season: None,
            episode: None,
            imdb_id: None,
            target: "chromecast:Bedroom TV".into(),
            url: "http://192.168.1.10:7890/hls/master.m3u8".into(),
            started_at: chrono::Utc::now(),
            pid: 0,
            has_subtitles: false,
            subtitle_lang: None,
            duration: None,
            quality: None,
            size: None,
            poster_url: None,
            ss_offset: 0.0,
            smooth: true,
            prepared_hls: true,
            cache_key: None,
        };
        assert_eq!(
            buffering_timeout_for_current_stream(Some(&current)),
            PREPARED_HLS_CHROMECAST_MAX_BUFFERING_DURATION_SECS
        );
    }

    #[test]
    fn fast_start_chromecast_uses_mid_buffering_timeout() {
        let current = CurrentStream {
            magnet: "magnet:?xt=urn:btih:def".into(),
            title: "Episode".into(),
            show: None,
            season: None,
            episode: None,
            imdb_id: None,
            target: "chromecast:Bedroom TV".into(),
            url: "http://192.168.1.10:7890/hls/master.m3u8".into(),
            started_at: chrono::Utc::now(),
            pid: 0,
            has_subtitles: false,
            subtitle_lang: None,
            duration: None,
            quality: None,
            size: None,
            poster_url: None,
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        };
        assert_eq!(
            buffering_timeout_for_current_stream(Some(&current)),
            FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS
        );
    }

    #[test]
    fn non_chromecast_keeps_legacy_buffering_timeout() {
        let current = CurrentStream {
            magnet: "magnet:?xt=urn:btih:ghi".into(),
            title: "Episode".into(),
            show: None,
            season: None,
            episode: None,
            imdb_id: None,
            target: "vlc:local".into(),
            url: "http://127.0.0.1:7890/stream/transcode".into(),
            started_at: chrono::Utc::now(),
            pid: 0,
            has_subtitles: false,
            subtitle_lang: None,
            duration: None,
            quality: None,
            size: None,
            poster_url: None,
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        };
        assert_eq!(
            buffering_timeout_for_current_stream(Some(&current)),
            MAX_BUFFERING_DURATION_SECS
        );
    }

    #[test]
    fn is_natural_eof_live_stream_no_duration() {
        // HLS live (duration unknown / <=0) — no EOF detection from
        // position. Returns false defensively.
        assert!(!is_natural_eof(None, Some(3000.0), 0.96));
        assert!(!is_natural_eof(Some(0.0), Some(3000.0), 0.96));
        assert!(!is_natural_eof(Some(-1.0), Some(3000.0), 0.96));
    }

    #[test]
    fn is_natural_eof_no_position_yet() {
        // Receiver hasn't reported a position yet (LOAD transient).
        // Can't decide — return false.
        assert!(!is_natural_eof(Some(3000.0), None, 0.96));
    }

    #[test]
    fn is_natural_eof_past_threshold_is_eof() {
        // 2900s of 3000s duration = 96.66% > 0.96 → natural EOF.
        assert!(is_natural_eof(Some(3000.0), Some(2900.0), 0.96));
    }

    #[test]
    fn is_natural_eof_below_threshold_not_eof() {
        // Apr 19 incident: 92% threshold killed Send Help (113 min) at
        // 1:43:54 with 8:42 of climax remaining. Pin that 92% is BELOW
        // current 96% threshold — i.e. mid-stream, not EOF.
        assert!(!is_natural_eof(Some(6780.0), Some(6240.0), 0.96)); // 92%
                                                                    // Actually-near-credits at 96.5% IS EOF.
        assert!(is_natural_eof(Some(6780.0), Some(6543.0), 0.96)); // 96.5%
    }

    #[test]
    fn should_save_position_skips_too_early() {
        // <30s into playback — don't save, mirrors do_play's auto-resume
        // threshold.
        assert!(!should_save_position(15.0, 0.0, 30.0, 30.0));
        assert!(!should_save_position(30.0, 0.0, 30.0, 30.0)); // exactly 30 fails (not >)
    }

    #[test]
    fn should_save_position_skips_too_recent() {
        // Position only advanced by <30s since last save — skip to keep
        // state.json writes to ~1/30s instead of ~1/poll.
        assert!(!should_save_position(120.0, 100.0, 30.0, 30.0));
    }

    #[test]
    fn should_save_position_ok_after_threshold_and_interval() {
        assert!(should_save_position(120.0, 60.0, 30.0, 30.0));
        assert!(should_save_position(35.0, 0.0, 30.0, 30.0));
    }

    // --- Local Bypass match decision (Apr 30, 2026 — extracted from do_play) ---
    //
    // The find_local_bypass_match helper extracts do_play's ~100-line
    // file-scan-and-match logic into a pure function. Tests cover the
    // decision matrix that was previously only exercised live (Apr 8,
    // 15, 18, 19, 25, 28, 29 incident-cluster). Any future refactor
    // that breaks any of these cases will fail here first.

    fn make_dense_mkv(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = parent.join(name);
        std::fs::write(&p, vec![0u8; 110 * 1024 * 1024]).unwrap();
        p
    }

    fn make_sparse_mkv(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = parent.join(name);
        let f = std::fs::File::create(&p).unwrap();
        crate::platform::sparse_len(&f, 200 * 1024 * 1024).unwrap();
        drop(f);
        p
    }

    /// RED before 2026-09-11: two complete copies of one film on disk (a 3.68 GB
    /// HEVC and a 41.28 GB remux, both named "Contact (1997) 1080p...") matched
    /// equally, and `read_dir` order decided which played. A request carrying the
    /// SMALL copy's size got the remux — 36.8 Mbps over a mobile hotspot, i.e.
    /// unwatchable. Both orders are asserted, because passing in one order and
    /// failing in the other is exactly the bug.
    #[test]
    fn find_local_bypass_prefers_the_size_the_caller_asked_for() {
        for reversed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let small_bytes = 105 * 1024 * 1024;
            let big_bytes = 160 * 1024 * 1024;
            let mut names = [
                (
                    "Contact (1997) 1080p H265 ita eng AC3-Licdom.mkv",
                    small_bytes,
                ),
                ("Contact (1997) 1080p.Remux.mkv", big_bytes),
            ];
            if reversed {
                names.reverse();
            }
            for (n, sz) in names {
                std::fs::write(root.path().join(n), vec![0u8; sz]).unwrap();
            }

            let got = find_local_bypass_match(
                root.path(),
                "Contact (1997)",
                Some("1080p"),
                small_bytes as u64,
                &std::collections::HashSet::new(),
            )
            .expect("a complete local copy exists");
            assert_eq!(
                std::fs::metadata(&got).unwrap().len(),
                small_bytes as u64,
                "expected the copy matching the requested size, got {:?} (reversed={})",
                got,
                reversed
            );
        }
    }

    /// The 2026-06-30 removal of the ±25% size window must survive the tie-break:
    /// a LONE copy still matches however far its size is from the request, since a
    /// different encode of the same film legitimately differs several-fold.
    #[test]
    fn find_local_bypass_lone_candidate_still_matches_at_any_size() {
        let root = tempfile::tempdir().unwrap();
        let on_disk = 160 * 1024 * 1024;
        std::fs::write(
            root.path().join("Contact (1997) 1080p.Remux.mkv"),
            vec![0u8; on_disk],
        )
        .unwrap();

        let got = find_local_bypass_match(
            root.path(),
            "Contact (1997)",
            Some("1080p"),
            (105 * 1024 * 1024) as u64,
            &std::collections::HashSet::new(),
        );
        assert!(
            got.is_some(),
            "a lone copy must match regardless of size delta"
        );
    }

    #[test]
    fn find_local_bypass_directory_match_with_done_marker() {
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("The.Boys.S05E03.1080p.FLUX");
        std::fs::create_dir_all(&inner).unwrap();
        let mkv = make_dense_mkv(&inner, "The.Boys.S05E03.1080p.FLUX.mkv");
        std::fs::write(inner.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(result.as_deref(), Some(mkv.as_path()));
    }

    #[test]
    fn find_local_bypass_top_level_file_match() {
        // The Apr 15 FLUX-file regression case.
        let root = tempfile::tempdir().unwrap();
        let mkv = make_dense_mkv(root.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(result.as_deref(), Some(mkv.as_path()));
    }

    #[test]
    fn find_local_bypass_top_level_file_accepts_complete_different_size_release() {
        // 2026-06-30: the ±25% top-level size window was removed (see
        // top_level_file_is_healthy). A COMPLETE (dense) copy of the right
        // episode whose size differs widely from the ranked torrent is now
        // REUSED, not re-downloaded — content identity is proven by
        // title+year+quality, completeness by the non-sparse check.
        let root = tempfile::tempdir().unwrap();
        make_dense_mkv(
            root.path(),
            "The.Night.Manager.S02E04.1080p.HEVC.x265-MeGusta.mkv",
        );
        let result = find_local_bypass_match(
            root.path(),
            "The Night Manager S02E04",
            Some("1080p"),
            1_696_512_081,
            &std::collections::HashSet::new(),
        );
        assert!(
            result.is_some(),
            "a complete different-size release of the right episode must be reused"
        );
    }

    #[test]
    fn find_local_bypass_returns_none_on_no_match() {
        let root = tempfile::tempdir().unwrap();
        make_dense_mkv(root.path(), "Different.Show.S01E01.mkv");
        assert!(find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            None,
            0,
            &std::collections::HashSet::new()
        )
        .is_none());
    }

    // ---- v3.6.0 Local Library Streaming: first_local_bypass_match ----
    // These pin the multi-root iteration ONLY (the single-root decision
    // matrix is already covered by the find_local_bypass_match suite above).
    // Proven-matchable fixture title reused so a matcher edge can't make
    // these flaky — they test root ordering, not token matching.

    #[test]
    fn first_local_bypass_match_scans_second_root_on_first_miss() {
        let r0 = tempfile::tempdir().unwrap();
        let r1 = tempfile::tempdir().unwrap();
        make_dense_mkv(r0.path(), "Different.Show.S01E01.mkv");
        let want = make_dense_mkv(r1.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let roots = vec![r0.path().to_path_buf(), r1.path().to_path_buf()];
        let got = first_local_bypass_match(
            &roots,
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(got.as_deref(), Some(want.as_path()));
    }

    #[test]
    fn a_much_smaller_copy_on_disk_is_judged_differently_by_the_two_play_paths() {
        // OPEN DECISION, pinned so it is visible rather than accidental (2026-10-03).
        // The picked release is 5 GB; a complete 160 MB copy of the same episode sits
        // at the top of the media directory.
        //
        // The Chromecast path (`do_play`) asks this matcher and nothing else, and the
        // matcher takes any complete top-level file whatever its size, so the small
        // copy plays in place of the pick without a word.
        //
        // The VLC path asks the same matcher and then applies the 2026-09-05 size
        // floor (`bypass_size_is_acceptable`), which refuses the same file, so the
        // picked release is fetched.
        //
        // Whether the Chromecast path should get the floor too is the viewer's call:
        // the web remote now shows the copy on disk either way.
        let media = tempfile::tempdir().unwrap();
        let small = make_dense_mkv(media.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let have = std::fs::metadata(&small).unwrap().len();
        let picked: u64 = 5 * 1024 * 1024 * 1024;
        let roots = vec![media.path().to_path_buf()];
        let cast_path = first_local_bypass_match(
            &roots,
            "The Boys S05E03",
            Some("1080p"),
            picked,
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            cast_path.as_deref(),
            Some(small.as_path()),
            "the Chromecast path takes the small copy"
        );
        assert!(
            !bypass_size_is_acceptable(have, picked),
            "the VLC path's floor refuses the same copy"
        );
    }

    #[test]
    fn first_local_bypass_match_media_dir_precedence_wins() {
        // Same title in BOTH roots. roots[0] (media_dir) MUST win — a
        // cached/just-downloaded copy beats a colder library copy.
        let media = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        let media_hit = make_dense_mkv(media.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let _library_hit = make_dense_mkv(library.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let roots = vec![media.path().to_path_buf(), library.path().to_path_buf()];
        let got = first_local_bypass_match(
            &roots,
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            got.as_deref(),
            Some(media_hit.as_path()),
            "media_dir (roots[0]) must take precedence over a library copy"
        );
    }

    #[test]
    fn first_local_bypass_match_tolerates_missing_root() {
        // A configured library root that does not exist must be skipped,
        // not fatal — the scan continues to later roots.
        let missing = std::path::PathBuf::from("/nonexistent/spela/library/root");
        let real = tempfile::tempdir().unwrap();
        let want = make_dense_mkv(real.path(), "The.Boys.S05E03.1080p.FLUX.mkv");
        let roots = vec![missing, real.path().to_path_buf()];
        let got = first_local_bypass_match(
            &roots,
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(got.as_deref(), Some(want.as_path()));
    }

    #[test]
    fn first_local_bypass_match_empty_roots_is_none() {
        assert!(first_local_bypass_match(
            &[],
            "The Boys S05E03",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        )
        .is_none());
    }

    // ---- v3.6.0 tier-3 health: curated-library DIRECTORY entry with
    // NO .spela_done marker AND no torrent size (serve-library passes 0).
    // This is the serve-library dead-on-arrival case caught at deploy.

    #[test]
    fn find_local_bypass_dir_no_marker_no_size_matches_curated_library() {
        // Library-shaped: `<root>/Inception (2010) [1080p]/<dense .mkv>`,
        // NO .spela_done, expected_bytes=0. Must match (tier 3).
        let root = tempfile::tempdir().unwrap();
        let film = root.path().join("Inception (2010) [1080p]");
        std::fs::create_dir_all(&film).unwrap();
        let mkv = make_dense_mkv(&film, "Inception.2010.1080p.BluRay.x264.mkv");
        let got = find_local_bypass_match(
            root.path(),
            "Inception 2010",
            Some("1080p"),
            0, // serve-library has no torrent-size context
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            got.as_deref(),
            Some(mkv.as_path()),
            "directory-style curated-library film must match without a .spela_done marker"
        );
    }

    #[test]
    fn find_local_bypass_dir_no_marker_no_size_rejects_sub_100mb_sample() {
        // A < 100 MB stub/sample in the dir must NOT match (tier-3 still
        // applies the top-level ≥100 MB sanity floor → samples excluded).
        let root = tempfile::tempdir().unwrap();
        let film = root.path().join("Possession (1981) [1080p]");
        std::fs::create_dir_all(&film).unwrap();
        std::fs::write(film.join("sample.mkv"), vec![1u8; 4 * 1024 * 1024]).unwrap();
        let got = find_local_bypass_match(
            root.path(),
            "Possession 1981",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert!(
            got.is_none(),
            "a <100MB sample must not satisfy tier-3 curated-library health"
        );
    }

    #[test]
    fn build_remote_stream_url_is_double_slash_safe() {
        assert_eq!(
            build_remote_stream_url("http://10.0.0.2:7891", "abc123"),
            "http://10.0.0.2:7891/library/stream?h=abc123"
        );
        // trailing slash on the configured origin must not double up
        assert_eq!(
            build_remote_stream_url("http://10.0.0.2:7891/", "abc123"),
            "http://10.0.0.2:7891/library/stream?h=abc123"
        );
    }

    // ---- race_ahead_safe: the local-file fast-cast gate ----
    // Frontier-catch is impossible when transcode speed S >= 1; we require
    // S >= 1.5 (jitter margin) AND >= 120s buffered AND >= 8s sampled.

    #[test]
    fn race_ahead_safe_true_for_fast_transcode_with_lead() {
        // 240s of content produced in 30s wall = 8x realtime, big cushion.
        assert!(race_ahead_safe(240.0, 30.0));
    }

    #[test]
    fn race_ahead_safe_false_for_realtime_transcode() {
        // 1x realtime (120s in 120s) — below the 1.5x margin → must wait.
        assert!(!race_ahead_safe(120.0, 120.0));
    }

    #[test]
    fn race_ahead_safe_false_when_lead_too_small() {
        // 8s buffered in 5s wall = 1.6x (fast enough) but < 12s absolute cushion.
        assert!(!race_ahead_safe(8.0, 5.0));
        // 12s cushion IS enough once past the min wall sample + fast enough.
        assert!(race_ahead_safe(18.0, 5.0)); // 18s buffered, 5s wall = 3.6x
    }

    #[test]
    fn race_ahead_safe_false_before_min_wall_sample() {
        // Big buffer but only 4s wall — spin-up burst, not a trustworthy
        // sustained-rate estimate yet.
        assert!(!race_ahead_safe(300.0, 4.0));
    }

    #[test]
    fn race_ahead_safe_boundary_exactly_1_5x_with_cushion() {
        // 180s in 120s = exactly 1.5x, lead 180 >= 120, wall 120 >= 8 → cast.
        assert!(race_ahead_safe(180.0, 120.0));
        // Just under 1.5x with the same cushion → keep waiting.
        assert!(!race_ahead_safe(120.0, 90.0)); // 1.33x
    }

    #[test]
    fn find_local_bypass_quality_mismatch_4k_target_skips_1080p() {
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("The.Boys.S05E03.1080p");
        std::fs::create_dir_all(&inner).unwrap();
        make_dense_mkv(&inner, "The.Boys.S05E03.1080p.mkv");
        std::fs::write(inner.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            Some("2160p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert!(
            result.is_none(),
            "4K request must not match 1080p disk content"
        );
    }

    #[test]
    fn find_local_bypass_skips_transcoded_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("The.Boys.S05E03");
        std::fs::create_dir_all(&inner).unwrap();
        // Only file inside is the transcode artifact — must NOT be picked.
        std::fs::write(
            inner.join("transcoded_aac.mp4"),
            vec![0u8; 110 * 1024 * 1024],
        )
        .unwrap();
        std::fs::write(inner.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            None,
            0,
            &std::collections::HashSet::new(),
        );
        assert!(result.is_none());
    }

    #[test]
    fn find_local_bypass_rejects_sparse_top_level_file() {
        let root = tempfile::tempdir().unwrap();
        make_sparse_mkv(root.path(), "The.Boys.S05E03.mkv");
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            None,
            0,
            &std::collections::HashSet::new(),
        );
        assert!(result.is_none(), "sparse top-level must be rejected");
    }

    #[test]
    fn find_local_bypass_year_filter_2026_excludes_2025() {
        // When request title contains 2026, only entries containing 2026
        // can match. Pin the year-filter behavior added Apr 15.
        let root = tempfile::tempdir().unwrap();
        let inner_2025 = root.path().join("The.Boys.S05E03.2025");
        std::fs::create_dir_all(&inner_2025).unwrap();
        make_dense_mkv(&inner_2025, "a.mkv");
        std::fs::write(inner_2025.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03 2026",
            None,
            0,
            &std::collections::HashSet::new(),
        );
        assert!(result.is_none(), "2025 entry must not match 2026 request");
    }

    // ---- 2026-08-23: episode-strict Local Bypass (season-pack aware). Real
    // release names copied verbatim from the on-disk Widow's Bay cache. ----

    #[test]
    fn bypass_match_title_recovers_episode_from_result_when_searching_none() {
        // A /home "Coming soon" tap searches "Show S01E06" as free text, so the
        // structured `searching` is None even though the results ARE E06. The
        // bypass title must recover SxxExx from the result title — else a bare
        // show title matches any on-disk episode of the show.
        let got = bypass_match_title(
            Some("Widow's Bay"),
            None,
            "Widows.Bay.S01E06.1080p.WEB.h264-GRACE[EZTVx.to].mkv",
        );
        assert_eq!(got, "Widow's Bay S01E06");
    }

    #[test]
    fn bypass_match_title_structured_episode_wins() {
        assert_eq!(
            bypass_match_title(Some("Widow's Bay"), Some((1, 6)), "irrelevant.mkv"),
            "Widow's Bay S01E06"
        );
    }

    #[test]
    fn bypass_match_title_movie_falls_back_to_show() {
        assert_eq!(
            bypass_match_title(
                Some("Predestination"),
                None,
                "Predestination.2014.1080p.mkv"
            ),
            "Predestination"
        );
    }

    #[test]
    fn find_local_bypass_episode_strict_does_not_serve_sibling_episode() {
        // Only E05 on disk; an E06 request must NOT be served the E05 file
        // (the bare-title-matches-any-episode bug).
        let root = tempfile::tempdir().unwrap();
        let e05 = root
            .path()
            .join("Widow's Bay (2026) s01e05 [Mkv - 1080p H264 - MultiLang Aac 2.0 - MultiSubs]");
        std::fs::create_dir_all(&e05).unwrap();
        make_dense_mkv(
            &e05,
            "Widow's Bay (2026) s01e05 What to Expect on your Trip.mkv",
        );
        std::fs::write(e05.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "Widow's Bay S01E06",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert!(
            result.is_none(),
            "E06 request must not match the E05 folder"
        );
    }

    /// 2026-11-07, real names from the server's media dir and the live list that
    /// evening: the ranker chose the FLUX `DV HDR` hybrid, and the profile 5 RAWR copy
    /// (played green an hour earlier) was complete on disk. One judge: the copy on disk
    /// is ranked like a listed release and may not be worse than the chosen one.
    #[test]
    fn on_disk_copy_is_judged_by_the_ranker_against_the_chosen_release() {
        let flux_name =
            "VisionQuest S01E02 Theseus 2160p DSNP WEB-DL DDP5 1 Atmos DV HDR H 265-FLUX.mkv";
        let rawr_name = "VisionQuest S01E02 Theseus 2160p DSNP WEB-DL DDP5 1 Atmos DV H 265-RAWR";
        let mut flux = ranked_source(1, "magnet:?xt=urn:btih:flux");
        flux.title = flux_name.into();
        flux.quality = "4k DV | HDR".into();
        flux.size = "4.03 GB".into();
        flux.file_index = Some(0);
        let mut rawr = ranked_source(2, "magnet:?xt=urn:btih:rawr");
        // Torrentio lists this one without the extension the file on disk carries.
        rawr.title = rawr_name.into();
        rawr.quality = "4k DV".into();
        rawr.size = "5.24 GB".into();
        rawr.file_index = Some(0);
        let search = crate::search::SearchResult {
            query: "VisionQuest S01E02".into(),
            show: None,
            searching: None,
            error: None,
            torrent_available: true,
            results: vec![flux.clone(), rawr.clone()],
        };
        let rawr_path = std::path::PathBuf::from(format!(
            "/mnt/media/www.UIndex.org    -    {rawr_name}/{rawr_name}.mkv"
        ));
        let flux_path = std::path::PathBuf::from(format!("/mnt/media/x/{flux_name}"));

        // VLC: the profile 5 copy may not replace the ranked hybrid.
        assert_eq!(
            on_disk_copy_judged_worse(&search, &flux, &rawr_path, false),
            vec!["Dolby Vision"]
        );
        // The hybrid's own copy is the chosen release: used.
        assert!(on_disk_copy_judged_worse(&search, &flux, &flux_path, false).is_empty());
        // Profile 5 tapped by hand: its own copy is used.
        assert!(on_disk_copy_judged_worse(&search, &rawr, &rawr_path, false).is_empty());
        // A copy that is not listed is judged by its names.
        let unlisted = std::path::PathBuf::from(format!(
            "/mnt/media/{rawr_name} REPACK/{rawr_name} REPACK.mkv"
        ));
        assert_eq!(
            on_disk_copy_judged_worse(&search, &flux, &unlisted, false),
            vec!["Dolby Vision"]
        );
    }

    #[test]
    fn same_release_name_sets_aside_case_and_the_extension() {
        assert!(same_release_name(
            "Show.S01E01.1080p-GRP",
            "show.s01e01.1080p-grp.mkv"
        ));
        assert!(same_release_name(
            "Show.S01E01.1080p-GRP.mp4",
            "Show.S01E01.1080p-GRP.mp4"
        ));
        assert!(!same_release_name(
            "Show.S01E01.1080p-GRP",
            "Show.S01E01.1080p-OTHER.mkv"
        ));
        assert!(!same_release_name("Show.S01E01.1080p-GRP", ""));
    }

    #[test]
    fn find_local_bypass_matches_episode_inside_season_pack() {
        // RED before 2026-08-23: a season-pack dir's NAME lacks "S01E06", so the
        // old matcher skipped the whole dir and the packed E06 was invisible →
        // needless re-download. Now the dir matches on show tokens + the inner
        // file is episode-gated, so ONLY the E06 file (never the E05 sibling) is
        // returned regardless of read_dir order.
        let root = tempfile::tempdir().unwrap();
        let pack = root
            .path()
            .join("Widows.Bay.S01.1080p.WEBRip.10Bit.DDP5.1.x265-NeoNoir");
        std::fs::create_dir_all(&pack).unwrap();
        make_dense_mkv(&pack, "Widows.Bay.S01E05.1080p.WEBRip.x265.mkv");
        let want = make_dense_mkv(&pack, "Widows.Bay.S01E06.1080p.WEBRip.x265.mkv");
        std::fs::write(pack.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "Widows Bay S01E06",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            result,
            Some(want),
            "packed E06 must be found + episode-exact"
        );
    }

    #[test]
    fn find_local_bypass_season_pack_missing_episode_is_none() {
        // A season pack that does NOT contain the requested episode must not
        // serve a sibling episode's file.
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("Widows.Bay.S01.1080p.WEBRip.x265-NeoNoir");
        std::fs::create_dir_all(&pack).unwrap();
        make_dense_mkv(&pack, "Widows.Bay.S01E05.1080p.WEBRip.x265.mkv");
        std::fs::write(pack.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "Widows Bay S01E07",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert!(result.is_none(), "no E07 in the pack → no match");
    }

    #[test]
    fn find_local_bypass_movie_unaffected_by_episode_gate() {
        // Regression: a movie (no SxxExx in the title) still matches by
        // title+year+quality — the episode gate must not fire.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Predestination.2014.1080p.BluRay.x264");
        std::fs::create_dir_all(&dir).unwrap();
        let want = make_dense_mkv(&dir, "Predestination.2014.1080p.BluRay.x264.mkv");
        std::fs::write(dir.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "Predestination",
            Some("1080p"),
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(result, Some(want));
    }

    #[test]
    fn find_local_bypass_skips_known_corrupt_top_level_file() {
        // Apr 30, 2026: corrupt-source-detection integration test.
        // A path flagged in `corrupt_files` (because a previous transcode's
        // ffmpeg.log surfaced corruption signals) MUST be skipped on
        // subsequent Local Bypass scans, even if the file otherwise
        // passes health checks.
        let root = tempfile::tempdir().unwrap();
        let mkv = make_dense_mkv(root.path(), "The.Boys.S05E03.FLUX.mkv");
        let mut corrupt = std::collections::HashSet::new();
        corrupt.insert(mkv.to_string_lossy().to_string());
        let result =
            find_local_bypass_match(root.path(), "The Boys S05E03", Some("1080p"), 0, &corrupt);
        assert!(
            result.is_none(),
            "marked-corrupt top-level file must be skipped"
        );
    }

    #[test]
    fn find_local_bypass_skips_known_corrupt_directory_file() {
        // Same defense for directory-internal media files.
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("The.Boys.S05E03.1080p.FLUX");
        std::fs::create_dir_all(&inner).unwrap();
        let mkv = make_dense_mkv(&inner, "The.Boys.S05E03.1080p.FLUX.mkv");
        std::fs::write(inner.join(".spela_done"), b"").unwrap();
        let mut corrupt = std::collections::HashSet::new();
        corrupt.insert(mkv.to_string_lossy().to_string());
        let result =
            find_local_bypass_match(root.path(), "The Boys S05E03", Some("1080p"), 0, &corrupt);
        assert!(
            result.is_none(),
            "marked-corrupt directory file must be skipped"
        );
    }

    #[test]
    fn find_local_bypass_no_year_in_request_matches_anything() {
        // When title has no year token, any title-matching entry is a
        // candidate. Pin the year-filter's defensive default.
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("The.Boys.S05E03.2025");
        std::fs::create_dir_all(&inner).unwrap();
        let mkv = make_dense_mkv(&inner, "a.mkv");
        std::fs::write(inner.join(".spela_done"), b"").unwrap();
        let result = find_local_bypass_match(
            root.path(),
            "The Boys S05E03",
            None,
            0,
            &std::collections::HashSet::new(),
        );
        assert_eq!(result.as_deref(), Some(mkv.as_path()));
    }

    // --- Local Bypass top-level file health (Apr 15, 2026 FLUX-file fix) ---

    #[test]
    fn test_top_level_file_is_healthy_rejects_below_100mb() {
        // Apr 15 fix: tiny partial files (e.g. a 5 MB stub from a failed
        // download) must NOT be Bypass candidates. Pin the 100 MB floor.
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("tiny.mkv");
        std::fs::write(&small, vec![0u8; 50 * 1024 * 1024]).unwrap(); // 50 MB
        assert!(!top_level_file_is_healthy(&small, 0));
    }

    #[test]
    fn test_top_level_file_is_healthy_accepts_dense_full_file() {
        // A non-sparse file ≥ 100 MB should pass. Use 110 MB so we're past
        // the floor. Standard write produces a fully-allocated file (no holes).
        let dir = tempfile::tempdir().unwrap();
        let healthy = dir.path().join("full.mkv");
        std::fs::write(&healthy, vec![0u8; 110 * 1024 * 1024]).unwrap();
        assert!(top_level_file_is_healthy(&healthy, 0));
    }

    #[test]
    fn test_top_level_file_is_healthy_rejects_sparse_file() {
        // Sparse file: logical 200 MB, physical near-zero (just the inode).
        // Pre-fix Local Bypass would happily probe this, ffmpeg reads zeros,
        // cast hangs at blue-icon. Sparse allocation must never be treated as complete.
        let dir = tempfile::tempdir().unwrap();
        let sparse = dir.path().join("sparse.mkv");
        let f = std::fs::File::create(&sparse).unwrap();
        crate::platform::sparse_len(&f, 200 * 1024 * 1024).unwrap(); // 200 MB logical, 0 physical
        drop(f);
        assert!(!top_level_file_is_healthy(&sparse, 0));
    }

    #[test]
    fn test_top_level_file_is_healthy_rejects_nonexistent_path() {
        // Symptom of stale Local Bypass cache reference; must return false
        // not panic.
        let nonexistent = std::path::Path::new("/tmp/spela-nonexistent-fixture-xxxxyyyyzzzz");
        assert!(!top_level_file_is_healthy(nonexistent, 0));
    }

    #[test]
    fn test_top_level_file_is_healthy_accepts_complete_different_bitrate_release() {
        // 2026-06-30: a COMPLETE (non-sparse) different-RELEASE copy of the
        // same episode whose size is far outside the ranked torrent's old
        // ±25% window must be reused, not re-downloaded. Content identity is
        // already proven upstream (title + year + quality); the non-sparse
        // check is the real completeness guard. Anchors the Pantheon
        // glhf(3.4GB)-vs-ranked-CATS(1.71GB) class of rejection.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("ep.mkv");
        std::fs::write(&f, vec![0u8; 300 * 1024 * 1024]).unwrap(); // 300 MB, dense
                                                                   // expected = 110 MB → file is ~2.7x, far outside the removed window.
        assert!(top_level_file_is_healthy(&f, 110 * 1024 * 1024));
    }

    #[test]
    fn test_top_level_file_is_healthy_rejects_sparse_partial_regardless_of_expected() {
        // The non-sparse check — NOT the (removed) size window — is the
        // completeness guard. A 32%-downloaded sparse partial whose logical
        // size differs from the ranked torrent stays rejected. This is the
        // ACTUAL Pantheon glhf shape (physical/logical ≈ 0.32).
        let dir = tempfile::tempdir().unwrap();
        let sparse = dir.path().join("partial.mkv");
        let fh = std::fs::File::create(&sparse).unwrap();
        crate::platform::sparse_len(&fh, 300 * 1024 * 1024).unwrap(); // 300 MB logical, ~0 physical
        drop(fh);
        assert!(!top_level_file_is_healthy(&sparse, 110 * 1024 * 1024));
    }

    /// 2026-09-14 anchor. Both names, both sizes and the `quality` string are
    /// copied VERBATIM from the live `last_search.json` and `/mnt/hdd/spela-media`
    /// on the server, mid-incident.
    ///
    /// The 4K HDR release carries a title with NO resolution, codec or group token,
    /// so normalized it is a strict PREFIX of the fully-downloaded 1080p REMUX
    /// beside it, and 22.20 GB against 21.89 GB is 1.4% — inside the ±12% window.
    /// The badge therefore read "✓ on disk" for a file holding 13% of its bytes,
    /// and the play that followed downloaded 21.89 GB it had promised were there.
    #[test]
    fn test_partial_badge_does_not_claim_a_different_resolutions_release() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();

        // The COMPLETE 1080p remux (22.20 GB live; scaled down, ratios preserved).
        let full = dir.path().join(
            "Terminator.3.Rise.of.the.Machines.2003.BluRay.1080p.TrueHD.5.1.AVC.REMUX-FraMeSToR.mkv",
        );
        let mut fh = std::fs::File::create(&full).unwrap();
        fh.write_all(&vec![1u8; 2220 * 10 * 1024]).unwrap(); // fully present
        fh.sync_all().unwrap();
        drop(fh);

        // The 4K HDR, 13% present — sparse, so `set_len` and never a written vec.
        let partial = dir
            .path()
            .join("Terminator 3 Rise of the Machines 2003.mkv");
        let mut fh = std::fs::File::create(&partial).unwrap();
        fh.write_all(&vec![1u8; 284 * 10 * 1024]).unwrap();
        crate::platform::sparse_len(&fh, 2189 * 10 * 1024).unwrap();
        fh.sync_all().unwrap();
        drop(fh);

        let four_k = crate::search::TorrentResult {
            id: 1,
            quality: "4k HDR".into(),
            title: "Terminator 3 Rise of the Machines 2003.mkv".into(),
            seeds: 12,
            size: "21890 KB".into(),
            source: "1337x".into(),
            magnet: "magnet:test".into(),
            info_hash: "x".into(),
            file_index: Some(0),
            partial_pct: None,
            cam: false,
            other_year: None,
            torrent_title: String::new(),
            languages: Vec::new(),
            dub: None,
            dolby_vision_p5: false,
        };

        let pct = result_partial_pct(dir.path(), &four_k)
            .expect("the 4K's own partial file should still be found");
        assert!(
            pct < 50,
            "the 4K is ~13% present; a 100 here means it matched the complete 1080p remux, got {pct}"
        );

        // And the 1080p remux, asked for by its own name, still reports complete —
        // the guard must not cost a correct match.
        let remux = crate::search::TorrentResult {
            quality: "1080p".into(),
            title:
                "Terminator.3.Rise.of.the.Machines.2003.BluRay.1080p.TrueHD.5.1.AVC.REMUX-FraMeSToR.mkv"
                    .into(),
            size: "22200 KB".into(),
            ..four_k.clone()
        };
        assert_eq!(result_partial_pct(dir.path(), &remux), Some(100));
    }

    /// The half the exact-name preference CANNOT cover: when the 4K's own file is
    /// not on disk at all, the complete 1080p remux is the only candidate, it
    /// forward-contains the generic 4K title, and its size is within 1.4%. Only the
    /// resolution guard refuses it. Without that guard this returns Some(100) and
    /// the badge promises a 4K that was never downloaded.
    #[test]
    fn test_partial_badge_refuses_a_lone_wrong_resolution_match() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join(
            "Terminator.3.Rise.of.the.Machines.2003.BluRay.1080p.TrueHD.5.1.AVC.REMUX-FraMeSToR.mkv",
        );
        let mut fh = std::fs::File::create(&full).unwrap();
        fh.write_all(&vec![1u8; 2220 * 10 * 1024]).unwrap();
        fh.sync_all().unwrap();
        drop(fh);

        let four_k = crate::search::TorrentResult {
            id: 1,
            quality: "4k HDR".into(),
            title: "Terminator 3 Rise of the Machines 2003.mkv".into(),
            seeds: 12,
            size: "21890 KB".into(),
            source: "1337x".into(),
            magnet: "magnet:test".into(),
            info_hash: "x".into(),
            file_index: Some(0),
            partial_pct: None,
            cam: false,
            other_year: None,
            torrent_title: String::new(),
            languages: Vec::new(),
            dub: None,
            dolby_vision_p5: false,
        };
        assert_eq!(
            result_partial_pct(dir.path(), &four_k),
            None,
            "a complete 1080p remux must never satisfy a 2160p result"
        );
    }

    #[test]
    fn test_result_partial_pct_reports_sparse_partial_and_skips_nonmatch() {
        use std::io::Write;
        let mk = |title: &str, size: &str| crate::search::TorrentResult {
            id: 1,
            quality: "1080p".into(),
            title: title.into(),
            seeds: 10,
            size: size.into(),
            source: "Test".into(),
            magnet: "magnet:test".into(),
            info_hash: "x".into(),
            file_index: Some(0),
            partial_pct: None,
            cam: false,
            other_year: None,
            torrent_title: String::new(),
            languages: Vec::new(),
            dub: None,
            dolby_vision_p5: false,
        };
        let dir = tempfile::tempdir().unwrap();
        // ~32%-downloaded sparse partial named like a real release (the Pantheon
        // glhf shape): 32 MB physically present, extended to 100 MB logical.
        let f = dir
            .path()
            .join("Pantheon.S01E01.1080p.WEB.h264-glhf[eztv.re].mkv");
        let mut fh = std::fs::File::create(&f).unwrap();
        fh.write_all(&vec![1u8; 32 * 1024 * 1024]).unwrap();
        crate::platform::sparse_len(&fh, 100 * 1024 * 1024).unwrap();
        fh.sync_all().unwrap();
        drop(fh);
        let fname = f.file_name().unwrap().to_string_lossy().to_string();

        // Same release + matching size → ~32% detected (allow block rounding).
        let pct = result_partial_pct(dir.path(), &mk(&fname, "100 MB"))
            .expect("partial should be detected for the matching release");
        assert!((28..=36).contains(&pct), "expected ~32%, got {}", pct);

        // Same NAME but a very different SIZE (a different encode of the same title)
        // → NOT on disk. This is the 2026-08-08 fix: size discriminates releases so
        // ten differently-sized results don't all match one file.
        assert!(
            result_partial_pct(dir.path(), &mk(&fname, "18 GB")).is_none(),
            "a differently-sized release must NOT match this file"
        );

        // Different release (CATS) → no cross-match, no partial.
        assert!(result_partial_pct(
            dir.path(),
            &mk(
                "Pantheon.S01E01.REPACK.1080p.WEBRip.x264-CATS.mkv",
                "100 MB"
            )
        )
        .is_none());

        // A release file INSIDE a generic library folder is matched by the FILE's
        // name, not the folder's (the 2026-08-08 Predestination bug: the folder
        // "X (2014) [1080p]" normalized to a substring of every 1080p result).
        let libdir = dir.path().join("Movie (2014) [1080p]");
        std::fs::create_dir(&libdir).unwrap();
        let inner = libdir.join("Movie.2014.1080p.BluRay.x264-GRP.mkv");
        let mut ih = std::fs::File::create(&inner).unwrap();
        ih.write_all(&vec![2u8; 50 * 1024 * 1024]).unwrap();
        ih.sync_all().unwrap();
        drop(ih);
        // The matching release (inner file name + size) is detected...
        assert!(
            result_partial_pct(
                dir.path(),
                &mk("Movie.2014.1080p.BluRay.x264-GRP.mkv", "50 MB")
            )
            .is_some(),
            "a release file inside a library folder must be detected"
        );
        // ...but a DIFFERENT release of the same title is NOT (the old reverse match
        // on the folder name would have wrongly flagged it).
        assert!(
            result_partial_pct(
                dir.path(),
                &mk("Movie.2014.1080p.WEB.x265-OTHER.mkv", "8 GB")
            )
            .is_none(),
            "a different release must not match via the generic folder name"
        );
    }

    #[test]
    fn is_valid_imdb_id_accepts_canonical_movie_id() {
        assert!(is_valid_imdb_id("tt1190634"));
        assert!(is_valid_imdb_id("tt0903747"));
    }

    #[test]
    fn is_valid_imdb_id_accepts_per_episode_form() {
        assert!(is_valid_imdb_id("tt1190634_s05e05"));
        assert!(is_valid_imdb_id("tt19854762_s02e08"));
        // Allow up to 3-digit season + 4-digit episode
        assert!(is_valid_imdb_id("tt1234567_s100e1234"));
    }

    #[test]
    fn is_valid_imdb_id_rejects_garbage() {
        // M7 defense: state.json size cap via input validation
        assert!(!is_valid_imdb_id("attacker_string_no_tt_prefix"));
        assert!(!is_valid_imdb_id("tt")); // no digits
        assert!(!is_valid_imdb_id("tt12345abc")); // non-numeric
        assert!(!is_valid_imdb_id("tt1234567890123")); // > 12 digits
        assert!(!is_valid_imdb_id(""));
    }

    #[test]
    fn is_valid_imdb_id_rejects_malformed_episode_suffix() {
        assert!(!is_valid_imdb_id("tt1234_s05")); // missing e
        assert!(!is_valid_imdb_id("tt1234_s05e")); // empty episode
        assert!(!is_valid_imdb_id("tt1234_s05e1234567")); // > 4-digit episode
        assert!(!is_valid_imdb_id("tt1234_s5e1abc")); // trailing garbage
        assert!(!is_valid_imdb_id("tt1234x_s5e1")); // wrong separator
    }

    #[test]
    fn is_valid_poster_url_accepts_tmdb_cdn() {
        assert!(is_valid_poster_url(
            "https://image.tmdb.org/t/p/w500/in1R2dDc421JxsoRWaIIAqVI2KE.jpg"
        ));
    }

    #[test]
    fn is_valid_poster_url_rejects_internal_targets() {
        // L7: defends against attacker-controlled poster_url that the
        // Chromecast would fetch directly, leaking IP reachability info.
        assert!(!is_valid_poster_url("http://192.168.1.10:6379/"));
        assert!(!is_valid_poster_url("http://localhost:80/"));
        assert!(!is_valid_poster_url("file:///etc/passwd"));
    }

    #[test]
    fn is_valid_poster_url_rejects_http_insecure() {
        // Even on TMDB hostname — must be https.
        assert!(!is_valid_poster_url("http://image.tmdb.org/foo.jpg"));
    }

    #[test]
    fn is_valid_poster_url_rejects_subdomain_lookalike() {
        // Defense: `image.tmdb.org.evil.com` would match a naive substring
        // check. Our check uses `starts_with` on the full URL prefix
        // including `://` and trailing slash, which forbids this.
        assert!(!is_valid_poster_url(
            "https://image.tmdb.org.evil.com/foo.jpg"
        ));
    }

    // --- Mutex poison recovery (Apr 30, 2026 — H3 security audit) ---

    #[test]
    fn lock_recover_returns_guard_after_poisoning() {
        // Poison the mutex by panicking in a thread that holds the guard.
        // After the panic, std::sync::Mutex::lock() returns PoisonError;
        // .unwrap() on that error is what burned us in the rustls cascade.
        // lock_recover MUST return a usable guard via PoisonError::into_inner.
        let m = std::sync::Arc::new(Mutex::new(42_i32));
        let m_clone = m.clone();
        let _ = std::thread::spawn(move || {
            let _guard = m_clone.lock().unwrap();
            panic!("intentional poisoning for test");
        })
        .join();

        // Sanity: bare .lock() returns Err on the poisoned mutex.
        assert!(m.lock().is_err());

        // The recovery path: lock_recover returns a usable guard.
        let guard = lock_recover(&m);
        assert_eq!(*guard, 42);
    }

    #[test]
    fn lock_recover_works_on_healthy_mutex() {
        // Smoke test: zero-impact on the healthy path.
        let m = Mutex::new(String::from("hello"));
        let guard = lock_recover(&m);
        assert_eq!(*guard, "hello");
    }

    // --- Host-header allowlist (Apr 30, 2026 — H2 security audit) ---

    #[test]
    fn parse_host_header_strips_port() {
        assert_eq!(
            parse_host_header("media-server.lan:7890"),
            "media-server.lan"
        );
        assert_eq!(parse_host_header("192.168.1.10:7890"), "192.168.1.10");
        assert_eq!(parse_host_header("localhost:7890"), "localhost");
    }

    #[test]
    fn parse_host_header_no_port() {
        assert_eq!(parse_host_header("media-server.lan"), "media-server.lan");
        assert_eq!(parse_host_header("localhost"), "localhost");
    }

    #[test]
    fn parse_host_header_handles_ipv6_loopback_with_port() {
        // RFC 7230 § 5.4 — IPv6 in Host headers is bracketed: `[::1]:7890`.
        // Strip the trailing `:port` after the closing bracket; keep `[::1]`.
        assert_eq!(parse_host_header("[::1]:7890"), "[::1]");
    }

    #[test]
    fn parse_host_header_handles_ipv6_no_port() {
        assert_eq!(parse_host_header("[::1]"), "[::1]");
    }

    #[test]
    fn compute_bind_addresses_dual_binds_on_specific_lan_ip() {
        // The Wilderpeople movie-night regression: --host 192.168.1.10 alone
        // left ffmpeg's loopback URL connection-refused. We MUST also bind
        // 127.0.0.1 in this case.
        let addrs = compute_bind_addresses("192.168.1.10", 7890);
        assert_eq!(addrs.len(), 2, "expected dual bind, got {:?}", addrs);
        assert!(addrs.contains(&"127.0.0.1:7890".to_string()));
        assert!(addrs.contains(&"192.168.1.10:7890".to_string()));
    }

    #[test]
    fn compute_bind_addresses_single_binds_on_loopback() {
        // --host 127.0.0.1 → single bind, not duplicated.
        let addrs = compute_bind_addresses("127.0.0.1", 7890);
        assert_eq!(addrs, vec!["127.0.0.1:7890".to_string()]);
    }

    #[test]
    fn compute_bind_addresses_single_binds_on_wildcard() {
        // --host 0.0.0.0 already covers loopback; don't add a second
        // 127.0.0.1 bind that would collide.
        let addrs = compute_bind_addresses("0.0.0.0", 7890);
        assert_eq!(addrs, vec!["0.0.0.0:7890".to_string()]);
    }

    #[test]
    fn compute_bind_addresses_single_binds_on_localhost_alias() {
        let addrs = compute_bind_addresses("localhost", 7890);
        assert_eq!(addrs, vec!["localhost:7890".to_string()]);
    }

    #[test]
    fn compute_bind_addresses_single_binds_on_ipv6_loopback_and_wildcard() {
        for h in ["::1", "::", "[::1]", "[::]"] {
            let addrs = compute_bind_addresses(h, 7890);
            assert_eq!(
                addrs.len(),
                1,
                "ipv6 loopback/wildcard {h:?} should single-bind"
            );
        }
    }

    #[test]
    fn compute_bind_addresses_loopback_is_always_first_when_dual() {
        // Bind order matters: a panic during the LAN bind should still
        // leave loopback up so that internal subprocesses can reach the
        // server while the operator investigates the LAN failure.
        let addrs = compute_bind_addresses("192.168.1.10", 7890);
        assert_eq!(addrs[0], "127.0.0.1:7890");
    }

    // --- is_idle_in_cold_start_window: protects Chromecast cold-start
    //     from being killed at stream_age=20s when DMR takes 25-60s ---

    #[test]
    fn is_idle_in_cold_start_window_protects_fresh_load_with_no_session() {
        // Wilderpeople second bug: cast_health_monitor's first poll sees
        // IDLE + media_session=None at stream_age=10-20s. Must NOT count
        // as failure; the receiver is still initializing.
        assert!(is_idle_in_cold_start_window(None, None, 10, 60));
        assert!(is_idle_in_cold_start_window(None, None, 20, 60));
        assert!(is_idle_in_cold_start_window(None, None, 59, 60));
    }

    #[test]
    fn is_idle_in_cold_start_window_releases_grace_at_window_boundary() {
        // After 60s with no session ever, the receiver is genuinely stuck.
        // Stop protecting; let cleanup proceed.
        assert!(!is_idle_in_cold_start_window(None, None, 60, 60));
        assert!(!is_idle_in_cold_start_window(None, None, 120, 60));
    }

    #[test]
    fn is_idle_in_cold_start_window_releases_grace_when_session_appears() {
        // Once Chromecast allocates a session ID, LOAD has acknowledged.
        // From then on, IDLE is real death (post-playing or LOAD-rejected).
        assert!(!is_idle_in_cold_start_window(Some(1), None, 5, 60));
        assert!(!is_idle_in_cold_start_window(
            Some(42),
            Some("IDLE"),
            30,
            60
        ));
    }

    #[test]
    fn is_idle_in_cold_start_window_releases_grace_after_playing() {
        // If we ever saw PLAYING / BUFFERING / PAUSED, this is mid-stream.
        // IDLE here is real death — receiver dropped the stream.
        assert!(!is_idle_in_cold_start_window(None, Some("PLAYING"), 10, 60));
        assert!(!is_idle_in_cold_start_window(
            None,
            Some("BUFFERING"),
            10,
            60
        ));
        assert!(!is_idle_in_cold_start_window(None, Some("PAUSED"), 10, 60));
    }

    #[test]
    fn is_idle_in_cold_start_window_handles_idle_class_prev_states() {
        // IDLE / UNKNOWN / "" are all "still warming up" — keep grace.
        // Only non-IDLE-class prev states (PLAYING/BUFFERING/PAUSED) end it.
        assert!(is_idle_in_cold_start_window(None, Some("IDLE"), 10, 60));
        assert!(is_idle_in_cold_start_window(None, Some("UNKNOWN"), 10, 60));
        assert!(is_idle_in_cold_start_window(None, Some(""), 10, 60));
    }

    #[test]
    fn is_idle_in_cold_start_window_pinning_test_for_wilderpeople_repro() {
        // Pin against regression: the EXACT log conditions from the
        // May 1 repro (10:46:46 cast_health_monitor started → 10:46:57
        // PRE-CLEANUP at stream_age=20s). With this helper applied, the
        // first-poll conditions resolve to in_cold_start=true and no
        // failure increment. Movie night never gets killed at 20s again.
        let stream_age_at_pre_cleanup = 20u64;
        assert!(is_idle_in_cold_start_window(
            None, // media_session=None throughout the failure
            None, // prev_state="<init>" before first poll
            stream_age_at_pre_cleanup,
            MIN_STREAM_AGE_FOR_RECAST_SECS, // 60s budget
        ));
    }

    #[test]
    fn compute_bind_addresses_does_not_expose_wan() {
        // The whole point of dual-bind: --host stays specific to LAN, so
        // WAN is never bound. This test is the canonical pin against a
        // future "convenient" change to bind 0.0.0.0 silently.
        let addrs = compute_bind_addresses("192.168.1.10", 7890);
        assert!(!addrs.iter().any(|a| a.starts_with("0.0.0.0:")));
        assert!(
            !addrs.iter().any(|a| a.contains("203.0.113.")), // the server's WAN /24
            "WAN IP must never appear in bind addresses, got {:?}",
            addrs
        );
    }

    #[test]
    fn compute_host_allowlist_includes_canonical_defaults() {
        let mut config = Config::default();
        config.stream_host = String::new();
        let allow = compute_host_allowlist(&config);
        assert!(allow.contains("localhost"));
        assert!(allow.contains("127.0.0.1"));
        // No deployment's hostname is built in: only loopback is allowed
        // until stream_host or allowed_hosts names more.
        assert_eq!(allow.len(), 2, "{allow:?}");
    }

    #[test]
    fn compute_host_allowlist_includes_stream_host_when_set() {
        let mut config = Config::default();
        config.stream_host = "192.168.1.10".into();
        let allow = compute_host_allowlist(&config);
        assert!(allow.contains("192.168.1.10"));
    }

    #[test]
    fn announced_local_name_is_an_allowed_host() {
        let mut config = Config::default();
        assert!(!compute_host_allowlist(&config).contains("spela.local"));
        config.announce_name = "Spela".into();
        assert!(compute_host_allowlist(&config).contains("spela.local"));
    }

    #[test]
    fn a_library_episode_plays_by_its_own_file_name() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "Dexter.S08E07.HDTV.x264-ASAP.mp4",
            "Show.And.Co.S01E01.The.Start.1080p.HDTV.x264-GRP.mkv",
        ] {
            let file = dir.path().join(name);
            // Real bytes: the health check refuses a sparse file.
            std::fs::write(&file, vec![1u8; 101 * 1024 * 1024]).unwrap();
            for root in [dir.path(), file.as_path()] {
                let got = find_local_bypass_match(root, name, None, 0, &Default::default());
                assert_eq!(
                    got.as_deref(),
                    Some(file.as_path()),
                    "{name} under {root:?}"
                );
            }
        }
    }

    #[test]
    fn compute_host_allowlist_includes_user_additions() {
        let mut config = Config::default();
        config.allowed_hosts = vec!["my-tailscale-name".into(), "100.64.1.5".into()];
        let allow = compute_host_allowlist(&config);
        assert!(allow.contains("my-tailscale-name"));
        assert!(allow.contains("100.64.1.5"));
    }

    #[test]
    fn compute_host_allowlist_skips_empty_user_additions() {
        // A `allowed_hosts = ["", "real"]` config (typo or accidental empty
        // entry) shouldn't allow empty Host headers (which is what some
        // attackers send).
        let mut config = Config::default();
        config.allowed_hosts = vec!["".into(), "real".into()];
        let allow = compute_host_allowlist(&config);
        assert!(!allow.contains(""));
        assert!(allow.contains("real"));
    }

    #[test]
    fn compute_host_allowlist_rejects_unknown_wan_ip() {
        // Defense-in-depth pin: the server's public WAN IP must NOT be in the
        // default allowlist. iptables is the first line; the host-header
        // middleware is the second. Verify the second doesn't spontaneously
        // accept the public IP if iptables ever lets it through.
        let config = Config::default();
        let allow = compute_host_allowlist(&config);
        assert!(!allow.contains("203.0.113.7"));
    }

    // --- Reaper grace period math (Apr 15, 2026 regression guards) ---
    //
    // The reaper's grace period is how long spela keeps HLS segments alive
    // after ffmpeg finishes transcoding but while the Chromecast is still
    // playing them. The old hardcoded 45-minute value bit the user twice:
    //   - too SHORT for a 63-min TV episode (cleanup fired mid-watch at
    //     the 30-min mark of S05E01)
    //   - too LONG for short clips (45 min of idle storage waste)
    // These tests pin the new duration-aware math so neither regression
    // can come back.

    #[test]
    fn test_grace_covers_63_minute_episode() {
        // 63-min episode, no seek → grace = 63*60 + 10*60 = 4380 s (73 min).
        // This is the scenario that failed in production Apr 15 at 18:30.
        let grace = compute_reaper_grace_secs(Some(3823.6), 0.0);
        assert!(
            grace >= 3823 + 600,
            "63-min episode needs at least 73 min grace, got {} s",
            grace
        );
    }

    #[test]
    fn test_grace_covers_three_hour_movie() {
        // 3-hour movie, no seek → grace = 180*60 + 10*60 = 11400 s (190 min).
        // The old 2700 s hardcoded grace would have cleaned up mid-movie.
        let grace = compute_reaper_grace_secs(Some(10800.0), 0.0);
        assert!(
            grace >= 10800 + 600,
            "3-hour movie needs at least 190 min grace, got {} s",
            grace
        );
    }

    #[test]
    fn test_grace_respects_seek_offset() {
        // 63-min episode with seek to 30 min → only 33 min of content remain.
        // Grace should be (3823.6 - 1800) + 600 = 2623.6 + 600 ≈ 2623 s.
        // (Historical 2700 s happened to work for THIS specific case, which
        // is why the bug went unnoticed for so long. But at seek_to=0 it
        // fails, as the Apr 15 incident shows.)
        let grace = compute_reaper_grace_secs(Some(3823.6), 1800.0);
        assert!(
            grace >= 2023 + 600,
            "post-seek grace should cover (duration-ss_offset)+cushion, got {} s",
            grace
        );
        assert!(
            grace < 4000,
            "post-seek grace should NOT allocate for the whole duration, got {} s",
            grace
        );
    }

    #[test]
    fn test_grace_floor_protects_short_clips() {
        // A 30-second clip with no seek → raw remaining = 30 s, +cushion=630 s.
        // The 5-minute floor doesn't kick in because the cushion already
        // puts us past it. Test with a truly degenerate 0-duration case too.
        let grace = compute_reaper_grace_secs(Some(30.0), 0.0);
        assert!(grace >= 300, "5-min floor should apply, got {} s", grace);
    }

    #[test]
    fn test_grace_floor_applies_to_zero_duration_gracefully() {
        // Duration = 0 is nonsense; we fall through to the 45-min default
        // rather than returning a nonsensically small grace period.
        let grace = compute_reaper_grace_secs(Some(0.0), 0.0);
        assert_eq!(grace, 2700, "duration=0 should use the legacy default");
    }

    #[test]
    fn test_grace_unknown_duration_uses_legacy_default() {
        // When ffprobe fails and we have no duration info, keep the
        // conservative 45-minute fallback — better than zero.
        assert_eq!(compute_reaper_grace_secs(None, 0.0), 2700);
        assert_eq!(compute_reaper_grace_secs(None, 1800.0), 2700);
    }

    // --- Reaper ownership (2026-11-03) ---
    // Every cache hit, Local Bypass and Mac-local play has pid 0, so pid alone
    // cannot tell two plays apart. A reaper left over from an earlier play
    // cleaned up the next play mid-episode (Search Party S03E10, 2 November):
    // it saw `current.pid == 0 == its own pid` and moved the live HLS dir away.
    fn reaper_test_stream(pid: u32, started_at: chrono::DateTime<chrono::Utc>) -> CurrentStream {
        CurrentStream {
            magnet: String::new(),
            title: "Search Party S03E10".into(),
            show: None,
            season: Some(3),
            episode: Some(10),
            imdb_id: Some("tt5460226".into()),
            target: "vlc:VLC".into(),
            url: "http://127.0.0.1:7890/hls/master.m3u8".into(),
            started_at,
            pid,
            has_subtitles: true,
            subtitle_lang: Some("eng".into()),
            duration: Some(1503.0),
            quality: Some("1080p".into()),
            size: None,
            poster_url: None,
            ss_offset: 0.0,
            smooth: false,
            prepared_hls: false,
            cache_key: None,
        }
    }

    #[test]
    fn reaper_does_not_own_a_later_play_with_the_same_pid() {
        let first = chrono::Utc::now() - chrono::Duration::minutes(4);
        let second = first + chrono::Duration::minutes(4);
        let current = reaper_test_stream(0, second);
        assert!(!reaper_owns_current(Some(&current), 0, first));
    }

    #[test]
    fn reaper_owns_its_own_play() {
        let started = chrono::Utc::now();
        let current = reaper_test_stream(7, started);
        assert!(reaper_owns_current(Some(&current), 7, started));
        assert!(!reaper_owns_current(Some(&current), 8, started));
        assert!(!reaper_owns_current(None, 7, started));
    }

    #[test]
    fn a_viewer_fetching_segments_is_still_watching() {
        let now = std::time::Instant::now();
        assert!(viewer_recently_fetched(
            Some(now - std::time::Duration::from_secs(8)),
            now
        ));
        assert!(!viewer_recently_fetched(
            Some(now - std::time::Duration::from_secs(REAPER_ACTIVITY_WINDOW_SECS + 1)),
            now
        ));
        assert!(!viewer_recently_fetched(None, now));
    }

    #[test]
    fn test_grace_seek_past_end_clamps_to_floor() {
        // Pathological: seek_to > duration. Remaining content is 0,
        // grace = max(0 + 600, 300) = 600 s. Still meaningful.
        let grace = compute_reaper_grace_secs(Some(1800.0), 3600.0);
        assert_eq!(grace, 600);
    }

    // --- Cast health monitor position-jump sanity check (Apr 15, 2026) ---

    #[test]
    fn test_position_jump_sanity_normal_playback() {
        // 30s wall, 30s absolute advance = 1x realtime — fine
        assert!(!is_position_jump_suspicious(30.0, 30.0));
        // 5s wall, 5s advance = normal poll cadence
        assert!(!is_position_jump_suspicious(5.0, 5.0));
    }

    #[test]
    fn test_position_jump_sanity_fast_playback() {
        // 30s wall, 60s absolute advance = 2x realtime — fine (2x double-speed)
        assert!(!is_position_jump_suspicious(30.0, 60.0));
        // 30s wall, 120s advance = exactly at the 2×+60s threshold boundary
        assert!(!is_position_jump_suspicious(30.0, 120.0));
    }

    #[test]
    fn test_position_jump_sanity_boundary_just_over() {
        // 30s wall, 120.1s advance = just over threshold → suspicious
        assert!(is_position_jump_suspicious(30.0, 120.1));
    }

    #[test]
    fn test_position_jump_sanity_impossible_advance() {
        // The Apr 15 incident scenario: 60s wall, 1796s advance = 30× realtime
        assert!(is_position_jump_suspicious(60.0, 1796.0));
        // Even more dramatic: 5s wall, 1000s advance
        assert!(is_position_jump_suspicious(5.0, 1000.0));
        // 30s wall, 3478s jump (the second play's phantom reading)
        assert!(is_position_jump_suspicious(30.0, 3478.0));
    }

    #[test]
    fn test_position_jump_sanity_first_tick_allowed() {
        // delta_wall = 0.0 (first tick, no baseline) → never suspicious.
        // cast_health_monitor initializes last_save_wall at monitor start,
        // so this path only fires for clock glitches.
        assert!(!is_position_jump_suspicious(0.0, 1000.0));
        assert!(!is_position_jump_suspicious(0.0, 10.0));
    }

    #[test]
    fn test_position_jump_sanity_rewind_allowed() {
        // User seeks backward via /api/seek — delta_abs is negative.
        // Must never be flagged (negative < positive threshold).
        assert!(!is_position_jump_suspicious(30.0, -100.0));
        assert!(!is_position_jump_suspicious(5.0, -5.0));
    }

    // --- Range header parsing (the silent Range feature) ---
    // Edge cases from Mar 26: Accept-Ranges/206 broke Chromecast,
    // so we parse Range but always respond 200

    #[test]
    fn test_parse_range_open_ended() {
        assert_eq!(parse_range_start(Some("bytes=12345-")), 12345);
    }

    #[test]
    fn test_parse_range_zero() {
        assert_eq!(parse_range_start(Some("bytes=0-")), 0);
    }

    #[test]
    fn test_parse_range_bounded_ignored() {
        // Bounded ranges must be ignored — file is growing, can't honor end byte
        assert_eq!(parse_range_start(Some("bytes=100-500")), 0);
    }

    #[test]
    fn test_parse_range_no_header() {
        assert_eq!(parse_range_start(None), 0);
    }

    #[test]
    fn test_parse_range_garbage() {
        assert_eq!(parse_range_start(Some("not-a-range")), 0);
    }

    #[test]
    fn test_parse_range_missing_prefix() {
        assert_eq!(parse_range_start(Some("12345-")), 0);
    }

    #[test]
    fn test_parse_range_large_offset() {
        // 100GB offset — should handle u64 range
        assert_eq!(parse_range_start(Some("bytes=107374182400-")), 107374182400);
    }

    #[test]
    fn test_parse_range_multipart_ignored() {
        // Multi-range not supported
        assert_eq!(parse_range_start(Some("bytes=0-100, 200-300")), 0);
    }

    // --- Cast receiver HTML ---

    #[test]
    fn test_receiver_html_embedded() {
        // The receiver HTML is embedded via include_str! — verify it's valid
        let html = include_str!("../static/cast-receiver.html");
        assert!(html.contains("cast_receiver_framework.js"));
        assert!(html.contains("cast-media-player"));
        assert!(html.contains("Rokkitt")); // Custom font
        assert!(html.contains("/api/cast-config")); // Self-configuration
        assert!(html.contains("intro-video")); // Intro element
        assert!(html.contains("overlay")); // Netflix-style overlay
        assert!(html.contains("seek-spinner")); // Seek-restart UI
        assert!(html.contains("error-overlay")); // Error recovery
    }

    #[test]
    fn test_receiver_html_has_position_reporting() {
        let html = include_str!("../static/cast-receiver.html");
        assert!(html.contains("/api/position")); // Position save endpoint
        assert!(html.contains("POSITION_REPORT_INTERVAL"));
    }

    #[test]
    fn test_receiver_html_has_subtitle_support() {
        let html = include_str!("../static/cast-receiver.html");
        assert!(html.contains("subtitle_url"));
        assert!(html.contains("TrackType.TEXT"));
        assert!(html.contains("text/vtt"));
    }

    // --- Web-remote SPA HTML ---

    #[test]
    fn test_remote_html_embedded() {
        // The web-remote SPA is embedded via include_str! (same pattern as
        // the cast receiver). Verify the asset is present and dark-first so
        // /remote can't regress to an empty body or a white-flash baseline.
        let html = include_str!("../static/remote.html");
        assert!(html.contains("spela remote")); // <title>
        assert!(html.contains("color-scheme")); // dark-first, no theme flash
        assert!(html.contains("width=device-width")); // mobile viewport (NFR-1)
        assert!(html.contains("#0b0b0f")); // dark background paints immediately
    }

    // --- Resume position ---

    #[test]
    fn test_resume_positions_default_empty() {
        let state = AppState::default();
        assert!(state.resume_positions.is_empty());
    }

    #[test]
    fn test_resume_positions_roundtrip() {
        let mut state = AppState::default();
        state.resume_positions.insert("tt10548174".into(), 2847.5);
        state.resume_positions.insert("tt5114356".into(), 1234.0);

        let json = serde_json::to_string(&state).unwrap();
        let loaded: AppState = serde_json::from_str(&json).unwrap();

        assert_eq!(loaded.resume_positions.get("tt10548174"), Some(&2847.5));
        assert_eq!(loaded.resume_positions.get("tt5114356"), Some(&1234.0));
        assert_eq!(loaded.resume_positions.get("tt0000000"), None);
    }

    #[test]
    fn test_resume_positions_survives_missing_field() {
        // Old state.json without resume_positions should still deserialize
        let json = r#"{"current":null,"history":[],"preferences":{"default_target":"chromecast","preferred_quality":"1080p"}}"#;
        let state: AppState = serde_json::from_str(json).unwrap();
        assert!(state.resume_positions.is_empty()); // Default empty
    }

    // --- Seek-restart validation ---

    #[test]
    fn test_seek_restart_negative_clamped() {
        // Negative seek time should be clamped to 0
        let t: f64 = -100.0;
        assert_eq!(t.max(0.0), 0.0);
    }

    #[test]
    fn test_seek_restart_zero_valid() {
        let t: f64 = 0.0;
        assert_eq!(t.max(0.0), 0.0);
    }

    #[test]
    fn test_seek_restart_large_value() {
        // 3 hours in seconds
        let t: f64 = 10800.0;
        assert_eq!(t.max(0.0), 10800.0);
    }

    #[test]
    fn test_parse_size_to_bytes_units() {
        assert_eq!(parse_size_to_bytes("1 GB"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size_to_bytes("1.5 GB"), Some(1610612736));
        assert_eq!(parse_size_to_bytes("700 MB"), Some(700 * 1024 * 1024));
        assert_eq!(parse_size_to_bytes("nonsense"), None);
    }

    #[test]
    fn test_title_tokens_match_sanitized_folder_names() {
        assert!(title_tokens_match(
            "Some.Movie.Title.2026.1080p.WEB-DL",
            "Some Movie Title"
        ));
        assert!(!title_tokens_match(
            "Some Other Movie 2026 1080p",
            "Some Movie Title"
        ));
    }

    #[test]
    fn test_local_bypass_does_not_trust_marker_when_expected_size_disagrees() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "spela-local-bypass-{}-{}",
            std::process::id(),
            nanos
        ));
        std::fs::write(&path, [0u8; 4096]).unwrap();

        assert!(!local_bypass_file_is_healthy(
            &path,
            true,
            1024 * 1024 * 1024
        ));
        assert!(local_bypass_file_is_healthy(&path, true, 0));
        assert!(!local_bypass_file_is_healthy(&path, false, 0));

        let _ = std::fs::remove_file(path);
    }

    // --- Auto-recast decision (Apr 25 + Apr 29, 2026 regression guards) ---
    //
    // `should_attempt_recast` is the gate that keeps a wedged Chromecast from
    // trapping cast_health_monitor in a pointless retry loop while ENABLING
    // recurring recovery for receivers that flake periodically. Apr 29
    // replaced the original Apr 25 lifetime cap-of-1 with a frequency cap
    // (cooldown) — see RECAST_COOLDOWN_SECS doc for rationale.
    //
    // These tests pin every guard so none of them can drift silently.

    #[test]
    fn test_recast_normal_mid_stream_death() {
        // Living-room-TV-style failure: ~12 min in, we have an HWM, no prior recast.
        // This is the primary recovery case — must attempt.
        assert!(should_attempt_recast(None, 720, true, false));
    }

    #[test]
    fn test_recast_unbounded_with_cooldown_satisfied() {
        // Apr 29, 2026: replaced the cap-of-1 — many recasts allowed as long
        // as the cooldown has elapsed since the last one. Hijack S2E2
        // Apr 28-29 incident showed that recurring receiver flakes are
        // recoverable via repeated recast, and the old cap was leaving the
        // user with permanently dead streams after the first recovery.
        // Cooldown satisfied → attempt regardless of attempt history depth.
        let just_above = RECAST_COOLDOWN_SECS;
        assert!(should_attempt_recast(Some(just_above), 720, true, false));
        assert!(should_attempt_recast(Some(600), 720, true, false));
        assert!(should_attempt_recast(Some(u64::MAX), 720, true, false));
    }

    #[test]
    fn test_recast_blocked_during_cooldown() {
        // Rapid-fire wedge protection — the actual purpose the original
        // cap-of-1 was trying to serve. A receiver that IDLEs within
        // seconds of LOAD must NOT trigger another recast immediately;
        // wait at least RECAST_COOLDOWN_SECS to confirm we're not in an
        // infinite LOAD/IDLE loop on a truly wedged device.
        assert!(!should_attempt_recast(Some(0), 720, true, false));
        assert!(!should_attempt_recast(Some(10), 720, true, false));
        assert!(!should_attempt_recast(
            Some(RECAST_COOLDOWN_SECS - 1),
            720,
            true,
            false
        ));
    }

    #[test]
    fn test_recast_rejects_startup_failures() {
        // Stream < 60 s old → the Chromecast failed the initial LOAD, not a
        // mid-stream flake. Re-LOAD won't help; those failures need stream_host
        // / transcode / manifest fixes. Don't waste the user's patience.
        assert!(!should_attempt_recast(None, 0, true, false));
        assert!(!should_attempt_recast(None, 30, true, false));
        assert!(!should_attempt_recast(None, 59, true, false));
        // Exactly at the threshold → attempt.
        assert!(should_attempt_recast(
            None,
            MIN_STREAM_AGE_FOR_RECAST_SECS,
            true,
            false
        ));
    }

    #[test]
    fn test_recast_requires_valid_hwm() {
        // No HWM → nothing sensible to seek to. Playback from ss_offset is a
        // worse UX than a clean cleanup + manual replay, because the user
        // loses their place silently.
        assert!(!should_attempt_recast(None, 720, false, false));
        assert!(!should_attempt_recast(Some(120), 720, false, false));
    }

    #[test]
    fn test_recast_min_stream_age_is_stable() {
        // The threshold is load-bearing for the "startup LOAD failure" guard
        // described in the constant's docstring. Raising it wastes mid-stream
        // recovery opportunities; lowering it wastes recovery attempts on
        // unrecoverable config failures. If this assertion needs to change,
        // update the doc comment on MIN_STREAM_AGE_FOR_RECAST_SECS too.
        assert_eq!(MIN_STREAM_AGE_FOR_RECAST_SECS, 60);
    }

    // --- v3.4.3 cast-seek target computation ---
    //
    // `compute_cast_seek_target` translates the user-facing
    // absolute-episode-position into the stream-relative position that
    // `cast.seek` expects. Boundary cases are pinned so the
    // BeforeStreamStart / PastEnd / InvalidInput error variants stay
    // semantically distinct.

    #[test]
    fn test_seek_target_in_range() {
        // Standard case: stream started with ss_offset=870 (resumed at 14:30);
        // user wants to seek to absolute 900s (15:00). Stream-relative = 30s.
        let target = compute_cast_seek_target(900.0, 870.0, Some(3700.0)).unwrap();
        assert!((target - 30.0).abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_at_ss_offset_boundary_is_zero() {
        // User asks to seek exactly to ss_offset → stream-relative 0.
        let target = compute_cast_seek_target(870.0, 870.0, Some(3700.0)).unwrap();
        assert!(target.abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_ss_offset_zero_passes_through() {
        // Non-transcoded play (ss_offset == 0): seek N is just N.
        let target = compute_cast_seek_target(1200.0, 0.0, Some(3700.0)).unwrap();
        assert!((target - 1200.0).abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_before_stream_start_errors() {
        // User wants to rewind before the transcode's start window.
        // Native `cast.seek` can't reach it; error tells them to re-transcode.
        let err = compute_cast_seek_target(600.0, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::BeforeStreamStart { .. }));
        let msg = err.message();
        assert!(msg.contains("re-transcode") || msg.contains("--seek"));
    }

    #[test]
    fn test_seek_target_zero_when_stream_starts_later_errors() {
        // The exact wart case: `spela seek 0` on a play that resumed at 14:30.
        let err = compute_cast_seek_target(0.0, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::BeforeStreamStart { .. }));
    }

    #[test]
    fn test_seek_target_past_end_errors() {
        // Beyond episode duration → error, regardless of ss_offset.
        let err = compute_cast_seek_target(4000.0, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::PastEnd { .. }));
    }

    #[test]
    fn test_seek_target_at_exact_duration_is_allowed() {
        // Exactly duration is treated as in-range (last instant of playback).
        // Past duration is the error.
        let target = compute_cast_seek_target(3700.0, 0.0, Some(3700.0)).unwrap();
        assert!((target - 3700.0).abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_unknown_duration_skips_past_end_check() {
        // When duration is unknown, we can't bound the past-end case. Allow
        // the seek through; cast.seek will fail if it's genuinely past end.
        let target = compute_cast_seek_target(10_000.0, 870.0, None).unwrap();
        assert!((target - 9130.0).abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_rejects_negative_input() {
        let err = compute_cast_seek_target(-5.0, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::InvalidInput { .. }));
    }

    #[test]
    fn test_seek_target_rejects_nan_and_infinity() {
        let err = compute_cast_seek_target(f64::NAN, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::InvalidInput { .. }));
        let err = compute_cast_seek_target(f64::INFINITY, 870.0, Some(3700.0)).unwrap_err();
        assert!(matches!(err, SeekTargetError::InvalidInput { .. }));
    }

    #[test]
    fn test_seek_target_zero_duration_skips_past_end_check() {
        // Duration of 0 isn't a real value (uninitialized) — should not
        // trigger PastEnd. Behaves like duration=None.
        let target = compute_cast_seek_target(100.0, 50.0, Some(0.0)).unwrap();
        assert!((target - 50.0).abs() < 1e-6);
    }

    #[test]
    fn test_seek_target_error_messages_are_actionable() {
        // BeforeStreamStart must point the user at the recovery path.
        let err = compute_cast_seek_target(100.0, 500.0, None).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("--seek"),
            "BeforeStreamStart message must point at `spela play --seek` recovery; got: {}",
            msg
        );
    }

    // --- v3.4.2 user-pause hard gate ---
    //
    // Anchored to the May 13 PM Night Manager S02E05 incident: user paused at
    // 15:19, walked away ~20 min, the CrKey 1.56 receiver app unloaded
    // (Paused→IDLE), cast_health_monitor's 3-poll IDLE-failure threshold
    // fired, and the Apr 25 auto-recast logic resumed playback from HWM
    // without user consent. User-stated preference verbatim: "I never want
    // that to happen". Fix: any session in which Paused was ever observed
    // disables auto-recast for the remainder.

    #[test]
    fn test_recast_blocked_by_user_pause_in_session() {
        // Even with all other guards green, paused_in_session=true must
        // unconditionally return false. This is the structural fix for the
        // May 13 PM incident.
        assert!(!should_attempt_recast(None, 720, true, true));
        assert!(!should_attempt_recast(Some(600), 720, true, true));
        assert!(!should_attempt_recast(Some(u64::MAX), 720, true, true));
    }

    #[test]
    fn test_recast_pause_gate_overrides_cooldown() {
        // The pause gate takes precedence over the cooldown-satisfied case
        // — even an "ideal" recast candidate is rejected when the user has
        // pressed pause this session.
        assert!(should_attempt_recast(
            Some(RECAST_COOLDOWN_SECS),
            720,
            true,
            false
        ));
        assert!(!should_attempt_recast(
            Some(RECAST_COOLDOWN_SECS),
            720,
            true,
            true
        ));
    }

    #[test]
    fn test_recast_pause_gate_orthogonal_to_other_guards() {
        // Each guard remains independently load-bearing. With
        // paused_in_session=false, the other 3 guards still apply as before.
        assert!(!should_attempt_recast(None, 0, true, false)); // stream_age < min
        assert!(!should_attempt_recast(None, 720, false, false)); // no HWM
        assert!(!should_attempt_recast(Some(0), 720, true, false)); // cooldown
    }

    #[test]
    fn test_recast_cooldown_is_stable() {
        // Apr 29, 2026 PM: pinning at 30s. Effective floor is
        // MAX_BUFFERING_DURATION_SECS=60s for BUFFERING-stuck path
        // (dominant failure mode), so cooldown only matters for
        // IDLE-driven recasts where 30s = 2× the 15s IDLE-detect window.
        // Loosening this would re-introduce the Apr 29 AM premature-cleanup
        // bug; tightening below ~20s risks rapid-fire LOAD spam on a
        // wedged device.
        assert_eq!(RECAST_COOLDOWN_SECS, 30);
    }

    // --- Stream-start fail-fast (May 13, 2026 v3.4.0) ---
    //
    // `should_fail_fast_stream_start` is the upstream complement to
    // `cast_health_monitor`'s cold-start IDLE protection. cast_health_monitor
    // handles "receiver acked LOAD but player_state stuck IDLE" — a
    // receiver-side wedge recoverable via recast. This helper handles the
    // upstream case: ffmpeg never produced a single HLS segment because
    // the torrent's first piece can't be fetched (starved swarm) or the
    // encoder crashed on bad source. The receiver hasn't even been told
    // about it yet at this point — fail-fast aborts the play before LOAD.
    //
    // These tests pin every aspect of the decision so the 20s threshold
    // can't drift silently and the truth table stays unambiguous.

    #[test]
    fn test_fail_fast_at_exact_20s_with_zero_segments_triggers() {
        // The boundary case: at exactly the threshold, with no progress,
        // we MUST trigger. The May 13 Cinecalidad-99-seeds case had 0
        // segments at the 60s pre-buffer timeout — this would have caught
        // it 40s earlier and auto-fallback to MeGusta-7116-seeds.
        assert!(should_fail_fast_with_deadline_default(20, 0));
    }

    #[test]
    fn test_fail_fast_just_below_20s_does_not_trigger() {
        // Cold-start patience: 19 s with 0 segments is normal for HEVC →
        // H.264 NVENC transcode bootstrap. Triggering at <20 s would
        // create false-positive auto-fallbacks on healthy slow-starting
        // streams.
        assert!(!should_fail_fast_with_deadline_default(19, 0));
        assert!(!should_fail_fast_with_deadline_default(10, 0));
        assert!(!should_fail_fast_with_deadline_default(0, 0));
    }

    #[test]
    fn test_fail_fast_any_segments_means_healthy() {
        // Once ffmpeg has produced even one segment, the encoder + torrent
        // are confirmed working. Don't fail-fast even past the 20 s
        // deadline — let the existing 60 s pre-buffer timeout handle
        // segment-count gating from there.
        assert!(!should_fail_fast_with_deadline_default(20, 1));
        assert!(!should_fail_fast_with_deadline_default(45, 5));
        assert!(!should_fail_fast_with_deadline_default(60, 10));
        assert!(!should_fail_fast_with_deadline_default(120, 100));
    }

    #[test]
    fn test_fail_fast_past_deadline_still_triggers_until_segments_appear() {
        // After 60s with 0 segments (existing pre-buffer timeout case),
        // fail-fast still applies — return error rather than cast with
        // 0 segments (the legacy 75s-blue-cast-icon failure mode).
        assert!(should_fail_fast_with_deadline_default(30, 0));
        assert!(should_fail_fast_with_deadline_default(60, 0));
        assert!(should_fail_fast_with_deadline_default(120, 0));
    }

    #[test]
    fn test_fail_fast_deadline_is_stable() {
        // Pinned: 20 s. Calibrated against MeGusta-class swarms (1000+
        // seeds) producing first segment within 5-10 s on the server's GTX
        // 1650. Loosening risks burning user patience; tightening risks
        // false-positives on healthy-but-slow startup. If this assertion
        // needs to change, also update the FAIL_FAST_STREAM_START_SECS
        // doc comment AND the seed-disparity-ranker docstring (Layer 1
        // and Layer 2 are co-calibrated).
        assert_eq!(FAIL_FAST_STREAM_START_SECS, 20);
    }

    #[test]
    fn test_fail_fast_replays_may13_2026_apr_may_incident() {
        // The exact failure trajectory of the May 13 incident: Cinecalidad
        // 99-seed H.264 → librqbit truncated stream at 50 bytes → ffmpeg
        // EBML parse failure → 0 segments produced for the entire 60 s
        // pre-buffer window. With fail-fast at 20 s, the play would have
        // errored out and handle_play's existing auto-retry loop would
        // have bumped to result_id=2 (MeGusta 7116 seeds) automatically.
        let observed_log_progression = &[
            (5, 0, false),  // 5s: still in cold start, OK
            (15, 0, false), // 15s: still in cold start, OK
            (20, 0, true),  // 20s: fail-fast NOW
            (60, 0, true),  // 60s: legacy timeout would have fired here
        ];
        for (elapsed, segments, expected_trigger) in observed_log_progression {
            assert_eq!(
                should_fail_fast_with_deadline_default(*elapsed, *segments),
                *expected_trigger,
                "elapsed={elapsed}s segments={segments} expected trigger={expected_trigger}"
            );
        }
    }

    #[test]
    fn test_apr29_morning_e2_resume_pattern_recovers() {
        // Replay the morning's E2 resume failure: CrKey 1.56 receiver
        // freezes for ~63s every ~70s (133s cycle). With the old 90s
        // cooldown, the 3rd recast was rejected (72s gap < 90s) leading
        // to premature cleanup. With 60s cooldown, recovery continues.
        // This case BREAKS at the OLD value (90s) but works at the NEW
        // value (60s), so it's a regression pin against future cooldown
        // tightening.
        let _healthy_for = 70; // CrKey holds Playing for ~70s before next freeze
        let _freeze_for = 63; // then freezes for 63s before recast can fire
        let cycle = 133; // sec — full Playing+Frozen cycle observed Apr 29 AM

        // First recast: no prior history, allowed (assuming stream age met)
        assert!(should_attempt_recast(None, 120, true, false));

        // Second recast: a full cycle later (133s gap, well above cooldown)
        assert!(should_attempt_recast(Some(cycle), 120 + cycle, true, false));

        // Third recast: another cycle later. Time gap from PRIOR recast.
        // Same as second — 133s gap.
        assert!(should_attempt_recast(
            Some(cycle),
            120 + 2 * cycle,
            true,
            false
        ));

        // The actual Apr 29 AM 3rd recast: 72s gap (between healthy_for=70
        // and the next stall threshold of 60s in BUFFERING-stall logic).
        // OLD (90s cooldown): rejected. NEW (60s cooldown): accepted.
        assert!(
            should_attempt_recast(Some(72), 200, true, false),
            "3rd recast at 72s gap MUST be allowed at the new 60s cooldown"
        );
    }

    #[test]
    fn test_max_buffering_duration_is_stable() {
        // Non-Chromecast and legacy fallback paths keep the old 30s
        // threshold. Chromecast now overrides it with tighter
        // per-mode thresholds.
        assert_eq!(MAX_BUFFERING_DURATION_SECS, 30);
        assert_eq!(FAST_CHROMECAST_MAX_BUFFERING_DURATION_SECS, 20);
        assert_eq!(PREPARED_HLS_CHROMECAST_MAX_BUFFERING_DURATION_SECS, 15);
    }

    // ---- Apr 29, 2026: VOD-padded manifest tests (B2) ----
    //
    // These pin the parser + manifest-builder so future regressions in the
    // VOD-padded mode are immediately visible. The B2 design replaces the
    // earlier `experimental_endlist_hack` (which caused chase-the-end /
    // HWM inflation by lying about total duration). B2 declares the full
    // duration upfront — receiver's clock matches reality.

    #[test]
    fn parse_extracts_header_entries_no_endlist() {
        let body = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:10.427089,
seg_00000.ts
#EXTINF:10.427078,
seg_00001.ts
";
        let (header, entries, had_endlist) = parse_hls_playlist_for_padding(body);
        assert!(!had_endlist);
        assert_eq!(
            header,
            vec![
                "#EXTM3U",
                "#EXT-X-VERSION:3",
                "#EXT-X-TARGETDURATION:10",
                "#EXT-X-MEDIA-SEQUENCE:0",
            ]
        );
        assert_eq!(entries.len(), 2);
        assert!((entries[0].0 - 10.427089).abs() < 1e-6);
        assert_eq!(entries[0].1, "seg_00000.ts");
        assert_eq!(entries[1].1, "seg_00001.ts");
    }

    #[test]
    fn parse_detects_endlist() {
        let body = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:6.0,
seg_00000.ts
#EXT-X-ENDLIST
";
        let (_, _, had_endlist) = parse_hls_playlist_for_padding(body);
        assert!(had_endlist, "ENDLIST presence must be detected");
    }

    #[test]
    fn parse_handles_empty_playlist() {
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n";
        let (header, entries, had_endlist) = parse_hls_playlist_for_padding(body);
        assert!(!had_endlist);
        assert_eq!(entries.len(), 0);
        assert_eq!(header.len(), 2);
    }

    #[test]
    fn padded_manifest_existing_endlist_is_passthrough() {
        // If ffmpeg already wrote ENDLIST (clean shutdown / completed
        // transcode), there's nothing to pad — return verbatim. Avoids
        // double-ENDLIST and preserves whatever metadata ffmpeg emitted.
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:6.0,\nseg_00000.ts\n#EXT-X-ENDLIST\n";
        let out = build_padded_vod_manifest(body, 60.0, 6.0);
        assert_eq!(out, body);
    }

    #[test]
    fn padded_manifest_predicts_correct_count_from_avg() {
        // 3 emitted segments avg 10s → remaining 600s → 60 segments
        // expected, plus +2 buffer = 62 total. We expect output to have
        // EXACTLY 62 entries (3 real + 59 placeholder) + ENDLIST.
        let body = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:10.0,
seg_00000.ts
#EXTINF:10.0,
seg_00001.ts
#EXTINF:10.0,
seg_00002.ts
";
        let out = build_padded_vod_manifest(body, 600.0, 6.0);
        let segment_count = out.matches("seg_").count();
        // 600s / 10s = 60 ceil + 2 buffer = 62
        assert_eq!(segment_count, 62);
        assert!(out.contains("#EXT-X-ENDLIST"));
        // Only ONE endlist
        assert_eq!(out.matches("#EXT-X-ENDLIST").count(), 1);
        // First three entries preserve their REAL extinf
        assert!(out.contains("#EXTINF:10.000000,\nseg_00000.ts"));
        // Placeholders are sequential past existing
        assert!(out.contains("seg_00059.ts"));
        assert!(out.contains("seg_00061.ts"));
        // Don't go past the predicted total
        assert!(!out.contains("seg_00062.ts"));
    }

    #[test]
    fn padded_manifest_no_emitted_segments_uses_default() {
        // No segments yet → fall back to default_segment_secs for prediction.
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n";
        let out = build_padded_vod_manifest(body, 60.0, 6.0);
        // 60s / 6s = 10 ceil + 2 = 12
        let segment_count = out.matches("seg_").count();
        assert_eq!(segment_count, 12);
        assert!(out.contains("#EXT-X-ENDLIST"));
    }

    /// The iPhone "endless Buffering…" bug, 2026-08-31.
    ///
    /// Body copied verbatim from the live pass-through playlist spela was serving
    /// for Star City S01E01 (`curl http://spela.home/hls/playlist.m3u8`), not
    /// hand-written: `#EXT-X-VERSION:7`, an `#EXT-X-MAP` init segment and `.m4s`
    /// segment names are exactly what ffmpeg's fmp4 muxer emits here.
    ///
    /// RED before the fix in two different ways, and the second is the one that
    /// bit: with a hardcoded `.ts` placeholder the padded manifest pointed at
    /// files that never exist, which is why `handle_hls_playlist` skipped padding
    /// for fMP4 at all — and an unpadded playlist has no ENDLIST, so iOS's native
    /// player treats it as LIVE and starts at the live edge instead of at 0.
    #[test]
    fn padded_manifest_pads_m4s_for_fmp4_passthrough() {
        let body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-TARGETDURATION:10\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\n",
            "#EXTINF:10.427000,\n",
            "seg_00000.m4s\n",
            "#EXTINF:10.427000,\n",
            "seg_00001.m4s\n",
        );
        let out = build_padded_vod_manifest(body, 120.0, 6.0);
        assert!(
            !out.contains(".ts"),
            "padded fMP4 manifest must not invent .ts placeholders:\n{out}"
        );
        assert!(out.contains("seg_00002.m4s"), "must pad in .m4s:\n{out}");
        // The init segment must survive padding, or the player has no decoder config.
        assert!(out.contains("#EXT-X-MAP:URI=\"init.mp4\""));
        // ENDLIST is the whole point: it makes the playlist VOD, so a native
        // player starts at segment 0 rather than at the live edge.
        assert!(out.contains("#EXT-X-ENDLIST"));
    }

    /// Same path, but before ffmpeg has written its first segment — there is no
    /// entry to read an extension from, so the `#EXT-X-MAP` header is the only
    /// evidence that this is fMP4. Without this fallback the very first playlist
    /// fetch of every x265 play would still hand out `.ts` names.
    #[test]
    fn padded_manifest_infers_m4s_from_ext_x_map_before_any_segment() {
        let body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-TARGETDURATION:10\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\n",
        );
        let out = build_padded_vod_manifest(body, 60.0, 6.0);
        assert!(out.contains("seg_00000.m4s"), "{out}");
        assert!(!out.contains(".ts"), "{out}");
    }

    /// Regression guard for the path that already worked: the NVENC mpegts
    /// transcode must keep getting `.ts` placeholders. (The Diplomat played
    /// correctly on the same iPhone, minutes before Star City did not.)
    #[test]
    fn padded_manifest_still_pads_ts_for_mpegts() {
        let body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:3\n",
            "#EXT-X-TARGETDURATION:6\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXTINF:6.000000,\n",
            "seg_00000.ts\n",
        );
        let out = build_padded_vod_manifest(body, 60.0, 6.0);
        assert!(out.contains("seg_00001.ts"), "{out}");
        assert!(!out.contains(".m4s"), "{out}");
    }

    /// The wrong-episode bug, 2026-08-31: the web remote always sends a title, so
    /// the old `req.title.is_none()` gate meant the episode-bearing identity was
    /// never derived, and a request for S01E02 matched the S01E01 file on disk.
    #[test]
    fn bypass_title_upgrades_a_caller_title_that_omits_the_episode() {
        // Exactly what the SPA sends: `d.show.title`, episode stripped.
        assert_eq!(
            choose_bypass_title(
                Some("Star City"),
                Some("Star City"),
                Some((1, 2)),
                "Star.City.S01E02.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
            ),
            Some("Star City S01E02".to_string())
        );
    }

    /// A caller that already named an episode is authoritative — don't second-guess
    /// it from the search context (which may be a stale `last_search`).
    #[test]
    fn bypass_title_leaves_an_explicit_episode_alone() {
        assert_eq!(
            choose_bypass_title(
                Some("Star City S01E03"),
                Some("Star City"),
                Some((1, 2)),
                "Star.City.S01E02.mkv",
            ),
            None
        );
    }

    /// Movies have no markers on either side, so the derived identity is just the
    /// show title — same string the old code produced. Unchanged behaviour.
    #[test]
    fn bypass_title_movie_is_unchanged() {
        assert_eq!(
            choose_bypass_title(
                Some("From Russia with Love"),
                Some("From Russia with Love"),
                None,
                "From.Russia.with.Love.1963.1080p.mkv",
            ),
            Some("From Russia with Love".to_string())
        );
    }

    #[test]
    fn padded_manifest_zero_remaining_returns_minimal_endlist() {
        // Edge case: ss_offset >= duration. Don't crash.
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n";
        let out = build_padded_vod_manifest(body, 0.0, 6.0);
        // No segments needed but still emit ENDLIST so receiver doesn't
        // think it's a live stream.
        assert!(out.contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn padded_manifest_never_under_predicts_emitted_count() {
        // Edge case: 100 emitted segments but remaining_duration is small
        // (e.g., user paused far past predicted). Output must include all
        // emitted entries — never truncate ffmpeg's actual output.
        let mut body = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-MEDIA-SEQUENCE:0\n",
        );
        for i in 0..100 {
            body.push_str(&format!("#EXTINF:10.0,\nseg_{:05}.ts\n", i));
        }
        let out = build_padded_vod_manifest(&body, 60.0, 6.0); // claims only 60s left
        let segment_count = out.matches("seg_").count();
        // Must have at LEAST the 100 emitted entries + 1 padding (max).
        assert!(segment_count >= 100);
    }

    #[test]
    fn padded_manifest_apr29_realistic_hijack_s2e2_case() {
        // Realistic: Hijack S2E2 episode is 48m40s = 2920s. With 10 segments
        // pre-buffered (avg ~10.4s), the receiver fetches the playlist for
        // the first time and needs to see total ≈ 2920s of content.
        let mut body = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:11\n#EXT-X-MEDIA-SEQUENCE:0\n",
        );
        for i in 0..10 {
            body.push_str(&format!("#EXTINF:10.4,\nseg_{:05}.ts\n", i));
        }
        let out = build_padded_vod_manifest(&body, 2920.0, 6.0);

        // Expected: ceil(2920 / 10.4) = 281 + 2 buffer = 283 segments
        let segment_count = out.matches("seg_").count();
        assert!(
            (283..=285).contains(&segment_count),
            "Expected ~283 segments for full Hijack S2E2 episode, got {}",
            segment_count
        );

        // Total declared duration ≈ 2920s (within tolerance — placeholder
        // EXTINF uses the avg so total ≈ count * 10.4 ≈ 2940-2960s).
        // Just sanity-check that ENDLIST is present and structure is sane.
        assert!(out.contains("#EXT-X-ENDLIST"));
        assert!(out.contains("#EXTINF:"));
    }

    // ---- Apr 28-29 Hijack S2E2 incident replay ----

    #[test]
    fn test_apr29_hijack_s2e2_recurring_idle_recovery() {
        // Reconstructs the exact pattern from journalctl (Hijack S2E2,
        // Apr 28-29). With Apr 25's cap-of-1, this case left the user
        // with a permanently dead stream after the second IDLE. With
        // Apr 29's rate-limit, every cycle recovers as long as the
        // receiver doesn't IDLE faster than the cooldown.

        // Stream age 32 min when first IDLE hit, no prior recast.
        let first_idle_secs_since_recast = None;
        let first_idle_stream_age = 32 * 60;
        assert!(
            should_attempt_recast(
                first_idle_secs_since_recast,
                first_idle_stream_age,
                true,
                false
            ),
            "First IDLE → recast permitted under both old and new logic"
        );

        // ~3 min later, second IDLE hits. Old logic rejected (cap=1);
        // new logic permits because cooldown is satisfied (180s >= 90s).
        let second_idle_secs_since_recast = Some(180);
        let second_idle_stream_age = 32 * 60 + 180;
        assert!(
            should_attempt_recast(
                second_idle_secs_since_recast,
                second_idle_stream_age,
                true,
                false
            ),
            "Second IDLE 3 min later → recast permitted with cooldown (was blocked by cap-of-1)"
        );
    }

    #[test]
    fn test_recast_blocks_simulated_wedge() {
        // Wedge case: receiver IDLEs every 15s (rapid-fire wedge — would
        // be infinite-loop without rate limit). Cooldown bounds the
        // recast frequency. The exact bound scales with cooldown.
        let mut elapsed_since_recast: u64 = 0;
        let stream_age: u64 = 120;
        let mut recast_count = 0;
        for _tick in 0..40 {
            // simulate 40 IDLE batches @ 15s apart
            if should_attempt_recast(Some(elapsed_since_recast), stream_age, true, false) {
                recast_count += 1;
                elapsed_since_recast = 0;
            } else {
                elapsed_since_recast += 15;
            }
        }
        // 40 ticks × 15 s = 600 s of wall time. With cooldown=30, max
        // theoretical recasts = ceil(600 / 30) = 20, plus the initial
        // recast at tick 0. Set the cap at 22 for a small margin against
        // tick-arithmetic rounding.
        assert!(
            recast_count <= 22,
            "Expected ≤ 22 recasts in 600s of 15s-period wedge at 30s cooldown; got {}",
            recast_count
        );
        // But it must fire at least 1 — otherwise we've broken normal recovery.
        assert!(
            recast_count >= 1,
            "Wedge protection must not block the FIRST recast"
        );
        // And it must NOT fire on every tick — that's the wedge spam we
        // were guarding against.
        assert!(
            recast_count < 40,
            "Recast firing on every tick = wedge protection broken"
        );
    }
}

/// Sanitize title for fuzzy matching (lowercase, no symbols, KEEP SPACES)
fn sanitize_title(title: &str) -> String {
    title
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn title_tokens_match(candidate: &str, title: &str) -> bool {
    let s_candidate = sanitize_title(candidate);
    let s_title = sanitize_title(title);
    let title_tokens: Vec<&str> = s_title.split_whitespace().collect();
    !title_tokens.is_empty()
        && title_tokens
            .iter()
            .all(|&token| s_candidate.contains(token))
}

#[cfg(test)]
mod vlc_readiness_completeness_tests {
    use super::{allocation_covers_file, is_physically_full};
    use std::fs::File;

    #[test]
    fn allocation_requires_every_byte_not_a_percentage() {
        assert!(!allocation_covers_file(1_402_781_696, 1_455_730_221));
        assert!(!allocation_covers_file(999_999, 1_000_000));
        assert!(!allocation_covers_file(0, 0));
        assert!(allocation_covers_file(1_000_000, 1_000_000));
        assert!(allocation_covers_file(1_003_520, 1_000_000)); // block rounding
    }

    #[cfg(unix)]
    #[test]
    fn near_complete_sparse_file_is_not_a_completed_download() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("near-complete.mkv");
        // Only 1 MiB is written; extending creates a missing tail smaller than 5%.
        std::fs::write(&path, vec![7u8; 1024 * 1024]).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        crate::platform::sparse_len(&file, 1024 * 1024 + 32 * 1024).unwrap();
        file.sync_all().unwrap();
        let meta = file.metadata().unwrap();
        assert!(
            meta.blocks() * 512 >= meta.len() * 95 / 100,
            "fixture must pass the old allowance"
        );
        assert!(!is_physically_full(&path, 0));
        assert!(!is_physically_full(&path, meta.len()));
    }

    /// The VLC readiness short-circuit used to accept whatever the LENIENT local-file
    /// resolver returned, and that resolver deliberately passes a sparse partial. It
    /// therefore reported "on disk, 100%, ready" over a half-downloaded file and VLC
    /// opened something with no tail (Star City S01E01: 845MB of a 9.6GB release).
    ///
    /// The fixture is a REAL sparse file rather than a hand-written size, because sparse
    /// is exactly the property under test and only the filesystem can produce it.
    #[test]
    fn a_sparse_partial_is_not_complete() {
        let dir = std::env::temp_dir().join(format!("spela_sparse_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("partial.mkv");
        let f = File::create(&path).unwrap();
        // Logical 500MB, zero blocks written — what a just-started torrent looks like.
        crate::platform::sparse_len(&f, 500 * 1024 * 1024).unwrap();
        drop(f);
        assert!(
            !is_physically_full(&path, 0),
            "a sparse file must not pass as complete — this is the check the readiness \
             short-circuit was missing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fully_written_file_is_complete() {
        let dir = std::env::temp_dir().join(format!("spela_full_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("done.mkv");
        // Small but genuinely written: physical blocks match logical length.
        std::fs::write(&path, vec![7u8; 256 * 1024]).unwrap();
        assert!(is_physically_full(&path, 0));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod vlc_stall_gate_tests {
    use super::{
        decide_start, ledger_title_for_release, mark_vlc_first_poll, race_switch_is_warranted,
        vlc_source_is_stalled, vlc_stall_gate_secs, StartState, START_FAILURE_MEMORY,
    };
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    #[test]
    fn a_poisoned_swarm_survives_because_it_has_peers() {
        // f30fdca measured HotD S03E04 at 0 bytes for ~30s, then 11MB: decoy peers
        // handshake but send nothing. Killing on bytes alone would kill this source
        // right before its breakthrough — the exact regression that fix exists to
        // prevent. It has peers, so it must NOT be judged stalled, however long it sits.
        assert!(!vlc_source_is_stalled(0, 12, 0, 300, 1_000_000_000, false));
    }

    #[test]
    fn a_trickle_of_speed_also_survives() {
        assert!(!vlc_source_is_stalled(0, 0, 900, 60, 1_000_000_000, false));
    }

    #[test]
    fn any_bytes_at_all_means_alive() {
        assert!(!vlc_source_is_stalled(1, 0, 0, 999, 1_000_000_000, false));
    }

    #[test]
    fn nothing_at_all_past_the_gate_is_dead() {
        assert!(vlc_source_is_stalled(0, 0, 0, 12, 1_000_000_000, false));
    }

    #[test]
    fn nothing_yet_but_inside_the_gate_gets_more_time() {
        assert!(!vlc_source_is_stalled(0, 0, 0, 11, 1_000_000_000, false));
    }

    #[test]
    fn a_large_source_gets_the_longer_gate() {
        // A 4K release legitimately takes longer to get its first pieces moving.
        assert_eq!(vlc_stall_gate_secs(9_000_000_000), 30);
        assert_eq!(vlc_stall_gate_secs(1_000_000_000), 12);
        assert!(!vlc_source_is_stalled(0, 0, 0, 20, 9_000_000_000, false));
        assert!(vlc_source_is_stalled(0, 0, 0, 30, 9_000_000_000, false));
    }

    #[test]
    fn a_release_name_resolves_to_the_title_the_ledger_holds() {
        // Real names from this project's own journal and fixtures. The ledger records
        // "Show SxxExx"; everything after the episode marker is scene noise.
        for (release, want) in [
            (
                "The.Diplomat.S03E07.PNG.2160p.10bit.NF.WEB-DL.DDP5.1.HEVC-Vyndros.mkv",
                "The Diplomat S03E07",
            ),
            (
                "Star.City.S01E08.1080p.HEVC.x265-MeGusta[EZTVx.to].mkv",
                "Star City S01E08",
            ),
            (
                "The.Diplomat.US.S03E07.1080p.WEB.h264-GRACE[EZTVx.to].mkv",
                "The Diplomat US S03E07",
            ),
            (
                "Star City (2026) - S01E08 - The Wolves (1080p ATV WEB-DL x265 Silence)",
                "Star City S01E08",
            ),
        ] {
            assert_eq!(ledger_title_for_release(release), want, "from {release:?}");
        }
    }

    #[test]
    fn a_release_with_no_episode_keeps_its_bare_title() {
        // A film, and a season pack: neither yields an episode, so neither can be
        // matched against a per-episode ledger row and both keep seeding until the
        // pruner takes them. That is the safe direction — see the doc comment.
        assert_eq!(
            ledger_title_for_release("From.Russia.with.Love.1963.UHD.BluRay.2160p.mkv"),
            "From Russia with Love"
        );
        assert!(!ledger_title_for_release("Star.City.S01.1080p.ATVP.WEB-DL.H.264").contains("E0"));
    }

    #[test]
    fn a_start_in_flight_is_reported_never_restarted() {
        // The readiness endpoint asks every ~1.5 s. A start already running must be
        // reported as running, not launched a second time.
        assert_eq!(
            decide_start(Some((&StartState::InFlight, Duration::from_secs(0)))),
            Some(StartState::InFlight)
        );
        assert_eq!(
            decide_start(Some((&StartState::InFlight, Duration::from_secs(600)))),
            Some(StartState::InFlight),
            "an unusually slow start is still that start, not a reason to pile on another"
        );
        assert_eq!(
            decide_start(Some((&StartState::Ready(7), Duration::from_secs(600)))),
            Some(StartState::Ready(7))
        );
    }

    #[test]
    fn nothing_recorded_means_go_and_start_one() {
        assert_eq!(decide_start(None), None);
    }

    #[test]
    fn a_failed_start_is_remembered_then_allowed_to_retry() {
        let failed = StartState::Failed("no peers".into());
        // Inside the window the answer is instant and unchanged — a poll every 1.5 s
        // must never re-serve the 20-second metadata timeout.
        assert_eq!(
            decide_start(Some((&failed, Duration::from_secs(0)))),
            Some(failed.clone())
        );
        assert_eq!(
            decide_start(Some((&failed, START_FAILURE_MEMORY))),
            Some(failed.clone()),
            "the boundary itself still answers from memory"
        );
        // Past it, try again. Swarms come back, and a permanent refusal would be the
        // seed bar's mistake wearing another costume.
        assert_eq!(
            decide_start(Some((
                &failed,
                START_FAILURE_MEMORY + Duration::from_secs(1)
            ))),
            None
        );
    }

    #[test]
    fn a_race_may_not_switch_away_from_a_source_that_is_still_starting() {
        // A healthy swarm delivers zero bytes for the first ten to fifteen seconds,
        // and the race used to fire on the first readiness poll about a second and a
        // half in. Every one of these is a source that should be left alone.
        assert!(
            !race_switch_is_warranted(0, 0, 0, 2),
            "first poll: far too early"
        );
        assert!(
            !race_switch_is_warranted(0, 0, 0, 7),
            "still inside the grace period"
        );
        // Any evidence of life exempts it, at any point.
        assert!(
            !race_switch_is_warranted(1, 0, 0, 600),
            "one byte is delivery"
        );
        assert!(
            !race_switch_is_warranted(0, 3, 0, 600),
            "peers but no bytes yet is the poisoned-swarm case"
        );
        assert!(
            !race_switch_is_warranted(0, 0, 2500, 600),
            "moving, however slowly"
        );
    }

    #[test]
    fn a_race_may_switch_once_the_source_has_shown_nothing_at_all() {
        assert!(
            race_switch_is_warranted(0, 0, 0, 8),
            "the grace boundary is inclusive"
        );
        assert!(race_switch_is_warranted(0, 0, 0, 30));
        // And it fires BEFORE the stall gate condemns the source outright, which is
        // the window in which a rescue is still worth attempting.
        assert!(race_switch_is_warranted(0, 0, 0, 9));
        assert!(!vlc_source_is_stalled(0, 0, 0, 9, 1_000_000_000, false));
    }

    #[test]
    fn a_torrent_still_initializing_is_never_stalled() {
        // Hashing existing data / resolving: no bytes, no peers, no speed, because it
        // has not started trying yet. librqbit reports the phase and this reads it —
        // condemning here would be the poisoned-swarm false positive one phase earlier.
        assert!(!vlc_source_is_stalled(0, 0, 0, 600, 1_000_000_000, true));
        // ...but once it IS live, the same numbers mean dead.
        assert!(vlc_source_is_stalled(0, 0, 0, 600, 1_000_000_000, false));
    }

    #[test]
    fn an_unknown_total_uses_the_short_gate() {
        // Metadata resolved but size unknown → treat as ordinary, not as large.
        assert_eq!(vlc_stall_gate_secs(0), 12);
    }

    // librqbit's progress_bytes counts every verified byte the torrent HAS, so a torrent
    // resumed from disk starts the readiness poll with bytes > 0. The gates must count
    // bytes delivered since the first poll, or a resumed source with no peers is never
    // judged dead (Search Party S03E10, 2026-11-03: 508 MB on disk, zero peers).
    const ON_DISK: u64 = 508_194_816;
    const TOTAL: u64 = 1_622_091_358;

    #[test]
    fn a_resumed_torrent_with_no_peers_is_dead_past_the_gate() {
        let mut m = HashMap::new();
        let t0 = Instant::now();
        let (_, d0) = mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t0);
        assert_eq!(d0, 0);
        let (first, d) =
            mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t0 + Duration::from_secs(13));
        assert_eq!(first, t0);
        assert_eq!(d, 0);
        assert!(vlc_source_is_stalled(d, 0, 0, 13, TOTAL, false));
        assert!(race_switch_is_warranted(d, 0, 0, 13));
    }

    #[test]
    fn a_resumed_torrent_that_receives_bytes_stays_alive() {
        let mut m = HashMap::new();
        let t0 = Instant::now();
        mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t0);
        let (_, d) = mark_vlc_first_poll(
            &mut m,
            1,
            ON_DISK + 16_384,
            false,
            t0 + Duration::from_secs(13),
        );
        assert_eq!(d, 16_384);
        assert!(!vlc_source_is_stalled(d, 0, 0, 13, TOTAL, false));
        assert!(!race_switch_is_warranted(d, 0, 0, 13));
    }

    #[test]
    fn the_baseline_and_the_clock_start_when_hashing_ends() {
        // While hashing, progress_bytes climbs as existing data is verified. A baseline
        // taken then would read the end of hashing as a delivery.
        let mut m = HashMap::new();
        let t0 = Instant::now();
        mark_vlc_first_poll(&mut m, 1, 100_000_000, true, t0);
        mark_vlc_first_poll(&mut m, 1, 300_000_000, true, t0 + Duration::from_secs(2));
        let t_live = t0 + Duration::from_secs(4);
        let (first, d0) = mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t_live);
        assert_eq!(first, t_live);
        assert_eq!(d0, 0);
        let (_, d) =
            mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t_live + Duration::from_secs(12));
        assert_eq!(d, 0);
    }

    #[test]
    fn a_fresh_torrent_counts_from_zero_as_before() {
        let mut m = HashMap::new();
        let t0 = Instant::now();
        mark_vlc_first_poll(&mut m, 1, 0, false, t0);
        let (_, d) = mark_vlc_first_poll(&mut m, 1, 0, false, t0 + Duration::from_secs(12));
        assert!(vlc_source_is_stalled(d, 0, 0, 12, 1_000_000_000, false));
        let (_, d) = mark_vlc_first_poll(&mut m, 1, 1, false, t0 + Duration::from_secs(12));
        assert!(!vlc_source_is_stalled(d, 0, 0, 12, 1_000_000_000, false));
    }

    #[test]
    fn each_torrent_keeps_its_own_baseline() {
        let mut m = HashMap::new();
        let t0 = Instant::now();
        mark_vlc_first_poll(&mut m, 1, ON_DISK, false, t0);
        let (_, d2) = mark_vlc_first_poll(&mut m, 2, 0, false, t0);
        assert_eq!(d2, 0);
        let (_, d1) = mark_vlc_first_poll(&mut m, 1, ON_DISK + 5, false, t0);
        assert_eq!(d1, 5);
    }
}

/// The web remote's pure helpers, exercised through `tests/spa_pure.mjs`.
///
/// static/remote.html is a deliberately build-free single asset, so there is nothing to
/// import from and most of it needs a DOM — a fine reason for the DOM-heavy parts to go
/// untested and a poor one for the pure policy functions. Running them from here means
/// `cargo test` remains the ONE command that covers the project, rather than a JS suite
/// nobody remembers to run.
#[cfg(test)]
mod spa_pure_tests {
    #[test]
    fn web_remote_pure_helpers() {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/spa_pure.mjs");
        let out = match std::process::Command::new("node").arg(script).output() {
            Ok(o) => o,
            // No node on this machine: SKIP rather than fail. A missing toolchain is not
            // a broken remote, and failing here would make the Rust suite unrunnable on a
            // host that never touches the frontend.
            Err(_) => {
                eprintln!("node not found — skipping the web-remote helper tests");
                return;
            }
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "web-remote pure helpers failed:\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("ALL PASS"), "unexpected output:\n{stdout}");
    }
}

#[cfg(test)]
mod vlc_enqueue_next_tests {
    use super::{next_episode_marker, urlencode_component};

    #[test]
    fn the_next_episode_is_the_one_after_it_in_the_same_season() {
        let (show, se) = next_episode_marker("Star City S01E01 The Eyes 1080p WEB-DL").unwrap();
        assert_eq!(se, "S01E02");
        assert!(
            show.to_lowercase().contains("star city"),
            "got show {show:?}"
        );
    }

    /// A REAL release name, copied from what is actually on disk. The show name must come
    /// out clean: parse_episode_markers alone only strips the SxxExx and leaves the rest,
    /// which produced "Star.City..1080p.HEVC.x265-MeGusta S01E02" and matched nothing.
    #[test]
    fn a_real_release_name_yields_a_clean_show_name() {
        let (show, se) = next_episode_marker("Star.City.S01E01.1080p.HEVC.x265-MeGusta").unwrap();
        assert_eq!(se, "S01E02");
        assert_eq!(show.trim(), "Star City", "release junk must not survive");
        let (show2, _) =
            next_episode_marker("The.Diplomat.US.S03E01.1080p.WEB.h264-GRACE[EZTVx.to]").unwrap();
        assert!(
            !show2.contains("1080p") && !show2.contains("GRACE"),
            "got {show2:?}"
        );
    }

    #[test]
    fn double_digit_episodes_keep_their_padding() {
        assert_eq!(
            next_episode_marker("Silo S03E09 Farewell").unwrap().1,
            "S03E10"
        );
        assert_eq!(next_episode_marker("Show S02E10").unwrap().1, "S02E11");
    }

    /// A film, or anything without a marker, has no "next" — returning a guess would
    /// enqueue something that does not exist.
    #[test]
    fn a_title_without_an_episode_marker_has_no_next() {
        assert!(next_episode_marker("The Matrix 1999 1080p BluRay").is_none());
        assert!(next_episode_marker("").is_none());
    }

    /// Deliberately does NOT cross a season boundary: the season's episode count is not
    /// knowable from the title, so rolling S01E10 into S02E01 would be a guess. The last
    /// episode of a season simply yields the non-existent next one, which the caller then
    /// fails to find locally and reports honestly — better than inventing a season jump.
    #[test]
    fn it_does_not_invent_a_season_rollover() {
        assert_eq!(next_episode_marker("Show S01E10").unwrap().1, "S01E11");
    }

    #[test]
    fn the_enqueued_url_component_is_escaped() {
        // Spaces and punctuation must survive the round trip into VLC's input= param.
        assert_eq!(
            urlencode_component("Star City S01E02"),
            "Star%20City%20S01E02"
        );
        assert_eq!(urlencode_component("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode_component("Widow's Bay"), "Widow%27s%20Bay");
        assert_eq!(
            urlencode_component("plain-Title_1.0~x"),
            "plain-Title_1.0~x"
        );
    }
}

#[cfg(test)]
mod vlc_subtitle_cache_tests {
    use super::{vlc_sub_cache_key, vlc_sub_cache_path};
    use std::path::Path;

    /// `fetch_subtitles` writes one shared `subtitle_eng.srt` per media dir, so two
    /// episodes fetched in succession overwrite each other's file. The cache key is
    /// what keeps them apart — real IMDb id from the Star City S01E06 search.
    #[test]
    fn episodes_of_one_show_get_distinct_keys() {
        let e6 = vlc_sub_cache_key("tt32140872", Some(1), Some(6));
        let e7 = vlc_sub_cache_key("tt32140872", Some(1), Some(7));
        assert_eq!(e6, "tt32140872_s01e06_eng");
        assert_ne!(e6, e7);
    }

    /// A film has no season/episode, and must not collide with that show's episodes.
    #[test]
    fn a_film_key_carries_no_episode_marker() {
        assert_eq!(vlc_sub_cache_key("tt0133093", None, None), "tt0133093_eng");
        assert_ne!(
            vlc_sub_cache_key("tt0133093", None, None),
            vlc_sub_cache_key("tt0133093", Some(1), Some(1))
        );
    }

    /// Keys go in their own subdirectory so the pruner's top-level media sweep and a
    /// `ls` of the media dir both stay readable.
    #[test]
    fn cache_path_is_under_a_subs_subdirectory() {
        let p = vlc_sub_cache_path(Path::new("/mnt/hdd/spela-media"), "tt32140872_s01e06_eng");
        assert_eq!(
            p,
            Path::new("/mnt/hdd/spela-media/subs/tt32140872_s01e06_eng.srt")
        );
    }
}

#[cfg(test)]
mod bypass_downgrade_floor_tests {
    use super::bypass_size_is_acceptable;

    /// The 2026-09-05 incident, in its real numbers: the ranker chose a 5.09 GB
    /// release and Local Bypass served a 1.00 GB x265 already on disk, because it
    /// matched on title and episode alone. The log said `expected 5465345884B`.
    #[test]
    fn a_one_gigabyte_rip_cannot_stand_in_for_a_five_gigabyte_release() {
        let want = 5_465_345_884; // straight out of the journal line
        let have = 1_050_000_000;
        assert!(!bypass_size_is_acceptable(have, want));
    }

    /// The case the June 2026 removal existed to protect, and which must keep
    /// working: a remux a few hundred MB smaller is the same encode class.
    #[test]
    fn a_slightly_smaller_remux_still_bypasses() {
        let want = 4_500_000_000;
        assert!(bypass_size_is_acceptable(want - 311 * 1024 * 1024, want));
    }

    /// Bigger is never a downgrade — same content at equal or better quality, or
    /// just a different container.
    #[test]
    fn bigger_is_always_fine() {
        assert!(bypass_size_is_acceptable(11_000_000_000, 5_000_000_000));
    }

    /// Missing information is not evidence of a downgrade: an unreadable size or
    /// an unparseable result size leaves the decision to the other health checks.
    #[test]
    fn unknown_sizes_do_not_refuse() {
        assert!(bypass_size_is_acceptable(0, 5_000_000_000));
        assert!(bypass_size_is_acceptable(1_000, 0));
    }

    /// Exactly at the boundary passes, so the threshold is inclusive and a file
    /// sitting on it does not flip between runs.
    #[test]
    fn the_boundary_itself_is_accepted() {
        let want = 4_000_000_000u64;
        assert!(bypass_size_is_acceptable((want as f64 * 0.75) as u64, want));
        assert!(!bypass_size_is_acceptable(
            (want as f64 * 0.74) as u64,
            want
        ));
    }
}

#[cfg(test)]
mod loading_progress_tests {
    use super::opening_progress_pct;
    #[test]
    fn bar_tracks_verified_opening_bytes_and_never_claims_ready_early() {
        assert_eq!(opening_progress_pct(8, 64, true, false), 20);
        assert_eq!(opening_progress_pct(64, 64, false, false), 90);
        assert_eq!(opening_progress_pct(64, 64, true, false), 99);
        assert_eq!(opening_progress_pct(64, 64, true, true), 100);
        assert_eq!(opening_progress_pct(0, 0, false, false), 0);
    }
}

#[cfg(test)]
mod client_location_tests {
    use super::{client_is_off_lan, effective_client_ip};
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// spela is LAN-only, so WireGuard is the only way in from mobile data or a
    /// hotspot. The laptop's tunnel address is the real one.
    #[test]
    fn the_wireguard_subnet_is_off_lan() {
        assert!(client_is_off_lan(ip("10.0.0.3")));
        assert!(client_is_off_lan(ip("10.0.0.7")));
    }

    #[test]
    fn the_home_lan_and_loopback_are_not() {
        assert!(!client_is_off_lan(ip("192.168.1.10")));
        assert!(!client_is_off_lan(ip("192.168.1.51")));
        assert!(!client_is_off_lan(ip("127.0.0.1")));
    }

    /// An unrecognised address is treated as ON-lan. A LAN-only service reached
    /// from an unknown address is far likelier to be a home device than a metered
    /// one, and the failure direction there is a needless quality cut.
    #[test]
    fn an_unknown_address_does_not_trigger_a_quality_cut() {
        assert!(!client_is_off_lan(ip("172.16.0.9")));
        assert!(!client_is_off_lan(ip("::1")));
    }

    /// The remote is reached through kamal-proxy, so the socket peer is the PROXY
    /// and the real client is only in the header.
    #[test]
    fn the_forwarded_header_is_used_when_the_peer_is_the_local_proxy() {
        assert_eq!(
            effective_client_ip(ip("127.0.0.1"), Some("10.0.0.3")),
            ip("10.0.0.3")
        );
        assert_eq!(
            effective_client_ip(ip("192.168.1.10"), Some("10.0.0.3, 192.168.1.60")),
            ip("192.168.1.60"),
            "the last entry is the one the proxy saw; earlier ones are the caller's own words"
        );
    }

    /// A proxy in a container is neither loopback nor the LAN. Until this case was
    /// covered, the off-LAN default never applied through it.
    #[test]
    fn a_vpn_client_is_seen_through_a_containerised_proxy() {
        assert_eq!(
            effective_client_ip(ip("172.18.0.5"), Some("10.0.0.3")),
            ip("10.0.0.3")
        );
    }

    /// …and ignored otherwise, since anything non-local could set it freely.
    #[test]
    fn the_forwarded_header_is_ignored_from_a_non_local_peer() {
        assert_eq!(
            effective_client_ip(ip("10.0.0.3"), Some("192.168.1.60")),
            ip("10.0.0.3"),
            "a remote client cannot claim to be on the LAN"
        );
    }

    #[test]
    fn a_missing_or_junk_header_falls_back_to_the_peer() {
        assert_eq!(effective_client_ip(ip("127.0.0.1"), None), ip("127.0.0.1"));
        assert_eq!(
            effective_client_ip(ip("127.0.0.1"), Some("not-an-ip")),
            ip("127.0.0.1")
        );
        assert_eq!(
            effective_client_ip(ip("127.0.0.1"), Some("")),
            ip("127.0.0.1")
        );
    }
}

#[cfg(test)]
mod home_only_tests {
    use super::{is_home_request, require_home_client};
    use std::net::{IpAddr, SocketAddr};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_home_network_and_the_vpn_get_in() {
        for (peer, header) in [
            ("127.0.0.1", None),
            ("::1", None),
            ("192.168.1.20", None),
            ("::ffff:192.168.1.20", None),
            ("10.0.0.3", None),
            ("100.101.102.103", None),
            ("fd00::5", None),
            ("fe80::1", None),
            // A proxy's own health check carries no header.
            ("172.18.0.5", None),
            ("172.18.0.5", Some("192.168.1.20")),
            ("172.18.0.5", Some("10.0.0.3")),
            ("172.18.0.5", Some("172.18.0.2")),
        ] {
            assert!(is_home_request(ip(peer), header), "{peer} {header:?}");
        }
    }

    #[test]
    fn the_internet_does_not() {
        for (peer, header) in [
            ("203.0.113.7", None),
            ("2001:db8::1", None),
            ("::ffff:203.0.113.7", None),
            // A caller can type anything into the header.
            ("203.0.113.7", Some("192.168.1.20")),
            ("172.18.0.5", Some("203.0.113.7")),
            // Typed first, seen last.
            ("172.18.0.5", Some("192.168.1.20, 203.0.113.7")),
            ("172.18.0.5", Some("2001:db8::1")),
            // The proxy could not see who it was.
            ("172.18.0.5", Some("172.18.0.1")),
            ("172.18.0.5", Some("")),
            ("172.18.0.5", Some("unknown")),
        ] {
            assert!(!is_home_request(ip(peer), header), "{peer} {header:?}");
        }
    }

    /// The same rule through a real socket, where the peer comes from the
    /// connection and two header lines can arrive.
    #[tokio::test]
    async fn the_gate_reads_the_socket_and_the_last_header_line() {
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(require_home_client));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let status = |lines: &'static [&'static str]| {
            let mut request = client.get(&url);
            for line in lines {
                request = request.header("x-forwarded-for", *line);
            }
            async move { request.send().await.unwrap().status().as_u16() }
        };
        assert_eq!(status(&[]).await, 200);
        assert_eq!(status(&["192.168.1.20"]).await, 200);
        assert_eq!(status(&["203.0.113.7"]).await, 403);
        assert_eq!(status(&["192.168.1.20", "203.0.113.7"]).await, 403);
        assert_eq!(status(&["203.0.113.7", "192.168.1.20"]).await, 200);
    }
}

#[cfg(test)]
mod opening_progress_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn opening_buffer_does_not_require_a_fraction_of_the_whole_file() {
        // A 64 MiB prefix of an 8 GiB movie is below 1%, yet is a real buffer.
        assert!(64.0 / 8192.0 < 0.01);
        assert!(vlc_opening_ready(false, true, true, false));
        assert!(!vlc_opening_ready(false, false, true, true)); // missing seek index
        assert!(!vlc_opening_ready(false, true, false, false)); // opening gap
        assert!(vlc_opening_ready(false, true, false, true)); // measured fast path
    }

    #[test]
    fn a_stuck_opening_is_logged_once_and_again_when_it_moves() {
        let mut p = BufferProgress::new(0, 0, Instant::now());
        assert!(p.worth_logging(16, false));
        assert!(!p.worth_logging(16, false));
        assert!(p.worth_logging(16, true));
        assert!(p.worth_logging(24, true));
    }

    #[test]
    fn cached_bytes_do_not_mask_a_stalled_opening_buffer() {
        let start = Instant::now();
        let mut p = BufferProgress::new(9_000_000, 1_400_000_000, start);
        for seconds in 1..90 {
            assert!(!p.stalled(
                9_000_000,
                1_400_000_000,
                false,
                start + Duration::from_secs(seconds)
            ));
        }
        assert!(p.stalled(
            9_000_000,
            1_400_000_000,
            false,
            start + Duration::from_secs(90)
        ));
        // A slower probe returning fewer bytes is not new download progress.
        assert!(p.stalled(
            8_000_000,
            1_400_000_000,
            false,
            start + Duration::from_secs(91)
        ));
        assert!(!p.stalled(
            10_000_000,
            1_400_000_000,
            false,
            start + Duration::from_secs(92)
        ));
    }
    #[test]
    fn retries_and_initialization_get_fresh_grace() {
        let start = Instant::now();
        let mut p = BufferProgress::new(0, 1_400_000_000, start);
        assert!(!p.stalled(0, 1_400_000_000, false, start + Duration::from_secs(120)));
        for seconds in 121..250 {
            assert!(!p.stalled(0, 1_400_000_000, true, start + Duration::from_secs(seconds)));
        }
        assert!(!p.stalled(0, 1_400_000_000, false, start + Duration::from_secs(250)));
    }
    #[test]
    fn pieces_outside_opening_buffer_keep_source_alive() {
        let start = Instant::now();
        let mut p = BufferProgress::new(9_000_000, 400_000_000, start);
        for seconds in 1..=300 {
            assert!(!p.stalled(
                9_000_000,
                400_000_000 + seconds * 1024,
                false,
                start + Duration::from_secs(seconds)
            ));
        }
        for seconds in 301..390 {
            assert!(!p.stalled(
                9_000_000,
                400_000_000 + 300 * 1024,
                false,
                start + Duration::from_secs(seconds)
            ));
        }
        assert!(p.stalled(
            9_000_000,
            400_000_000 + 300 * 1024,
            false,
            start + Duration::from_secs(390)
        ));
    }
    /// Polls four times a second for `secs`, with `rate` bytes a second arriving.
    fn arriving(on_disk: u64, rate: f64, secs: f64) -> (BufferProgress, Instant) {
        let start = Instant::now();
        let mut p = BufferProgress::new(0, on_disk, start);
        let mut now = start;
        for i in 0..=(secs * 4.0) as u64 {
            now = start + Duration::from_millis(i * 250);
            p.record_arrival(on_disk + (rate * i as f64 / 4.0) as u64, now);
        }
        (p, now)
    }

    #[test]
    fn a_slow_pick_gets_its_best_seeded_equal_beside_it() {
        let r = |id: usize, title: &str, seeds: u32, size: &str| {
            serde_json::from_value::<crate::search::TorrentResult>(json!({
                "id": id, "title": title, "seeds": seeds, "size": size, "quality": "",
                "source": "", "magnet": format!("magnet:?xt=urn:btih:{id:040}"),
                "info_hash": format!("{id:040}"),
            }))
            .unwrap()
        };
        let mut list = vec![
            r(1, "A.2160p.HEVC", 900, "10 GB"),
            r(2, "B.2160p.HEVC", 20, "10 GB"),
            r(3, "C.2160p.HEVC", 30, "9 GB"),
            r(4, "D.2160p.HEVC", 80, "9 GB"),
            r(5, "E.1080p.HEVC", 999, "9 GB"),
        ];
        let rival =
            |list: &[crate::search::TorrentResult], id| rivals_for(list, id).first().map(|r| r.id);
        let ahead = |list: &[crate::search::TorrentResult]| {
            likely_plays(list).iter().map(|r| r.id).collect::<Vec<_>>()
        };
        assert_eq!(ahead(&list), [1, 4, 2], "the pick, its rival, the next");
        assert_eq!(ahead(&list[4..]), [5]);
        assert!(ahead(&[]).is_empty());
        assert_eq!(rival(&list, 2), Some(4), "never 1: he passed it over");
        assert_eq!(rival(&list, 4), None, "a smaller picture is no equal");

        // Another equal is started only when nothing has come from those that run, and once each.
        let next = |running: &[usize], secs, arrived| {
            let of = |id: &usize| list.iter().find(|r| r.id == *id).unwrap();
            let running: Vec<Release> = running
                .iter()
                .map(|id| (*id, of(id).magnet.clone(), None))
                .collect();
            let since = std::time::Duration::from_secs(secs);
            next_rival(&list, 1, &running, since, arrived).map(|r| r.0)
        };
        assert_eq!(next(&[], 0, false), Some(4), "the best seeded equal first");
        assert_eq!(next(&[4], 1, false), None, "it has had one second");
        assert_eq!(next(&[4], 4, true), None, "something is arriving");
        assert_eq!(next(&[4], 4, false), Some(3), "both are silent");
        assert_eq!(next(&[4, 3], 60, false), None, "never more than two");

        list[3].info_hash = list[1].info_hash.clone();
        assert_eq!(rival(&list, 2), Some(3), "the same torrent is no rival");
        list[2].magnet.clear();
        assert_eq!(rival(&list, 2), None);
        assert_eq!(rival(&list, 9), None);
    }

    #[test]
    fn vlc_opens_early_only_on_measured_delivery() {
        // 20 Mbit/s of video: 2.5 MB is one second of it.
        const BITRATE: u64 = 20_000_000;
        const SEC: f64 = 2_500_000.0;
        let secs = |n: f64| (n * SEC) as u64;
        let opens = |times: f64, measured: f64, here: f64| {
            let (p, now) = arriving(1_000_000_000, times * SEC, measured);
            p.early_opening(secs(here), BITRATE, now)
        };
        assert!(opens(2.1, 2.0, 3.1), "fast: three seconds are enough");
        assert!(!opens(2.1, 2.0, 2.0), "but not two");
        assert!(
            !opens(2.1, 1.0, 9.0),
            "one second of delivery proves nothing"
        );
        assert!(!opens(1.6, 4.0, 5.0));
        assert!(opens(1.6, 4.0, 8.1));
        assert!(!opens(1.3, 7.0, 12.0));
        assert!(opens(1.3, 7.0, 20.1));
        assert!(!opens(0.9, 7.0, 21.0), "slower than the film plays");
        assert!(!opens(0.0, 7.0, 21.0), "what lay on disk is no delivery");
        // Six seconds at three times the bitrate, then nothing for two.
        let (mut p, now) = arriving(0, 3.0 * SEC, 6.0);
        assert!(p.early_opening(secs(21.0), BITRATE, now));
        let later = now + Duration::from_secs(2);
        p.record_arrival((18.0 * SEC) as u64, later);
        assert!(
            !p.early_opening(secs(21.0), BITRATE, later),
            "it has stopped"
        );
        // Paused and resumed: the count starts over, and so does the measurement.
        p.record_arrival(1000, later + Duration::from_secs(1));
        assert!(p.delivery(0.5, later + Duration::from_secs(1)).is_none());
        let (p, now) = arriving(0, 9.0 * SEC, 7.0);
        assert!(!p.early_opening(secs(21.0), 0, now), "bitrate unknown");
        assert!(
            !p.early_opening(3_000_000, 1_000_000, now),
            "a tiny bitrate still needs a few megabytes"
        );
    }
}

#[cfg(test)]
mod title_meta_score_tests {
    use super::*;

    fn cache_with(key: &str, rt: i64, ts: u64, v: u64) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert(
            key.into(),
            json!({"_ts": ts, "_v": v, "data": {"rt": rt, "overview": "long synopsis", "poster_url": "p"}}),
        );
        m
    }

    /// Slots copied from the live cache on Darwin (2026-11-22): a title with no year and no
    /// id, and an auto-kind lookup by IMDb id.
    #[test]
    fn cache_key_matches_the_slots_already_on_disk() {
        assert_eq!(
            title_meta_cache_key("movie", "5-25-77", None, None, None),
            "movie:5-25-77:"
        );
        assert_eq!(
            title_meta_cache_key("auto", "Scavengers Reign", None, Some("tt21056886"), None),
            "auto:itt21056886"
        );
        assert_eq!(
            title_meta_cache_key("tv", "The Curse", None, None, Some(2023)),
            "tv:the curse:2023"
        );
        assert_eq!(
            title_meta_cache_key("movie", "x", Some(5), Some("tt1"), Some(2000)),
            "movie:t5",
            "tmdb id wins over imdb id and title"
        );
    }

    #[test]
    fn a_cached_score_is_attached_to_the_entry_the_page_would_look_up() {
        let cache = cache_with("movie:booksmart:", 91, 1, 6);
        let mut movies = vec![json!({"title": "Booksmart", "source": "user"})];
        attach_cached_scores(&mut movies, Some("movie"), &cache);
        assert_eq!(movies[0]["rt"], 91);
        assert_eq!(movies[0]["rt_score"], 91);
        assert_eq!(movies[0]["meta"]["rt"], 91);
        assert!(
            movies[0]["meta"].get("overview").is_none(),
            "the synopsis stays server-side"
        );
    }

    #[test]
    fn the_kind_comes_from_the_list_or_from_media_type() {
        let cache = cache_with("tv:the curse:2023", 93, 1, 6);
        let mut picks = vec![json!({"title": "The Curse", "media_type": "tv", "year": 2023})];
        attach_cached_scores(&mut picks, None, &cache);
        assert_eq!(picks[0]["rt"], 93);
        // The same title as a movie is a different slot and gets nothing.
        let mut as_movie = vec![json!({"title": "The Curse", "media_type": "movie", "year": 2023})];
        attach_cached_scores(&mut as_movie, None, &cache);
        assert!(as_movie[0].get("rt").is_none());
    }

    /// A title with no cached score keeps whatever it had, so the page still shows the
    /// saved score and looks the live one up itself.
    #[test]
    fn an_uncached_entry_is_left_untouched() {
        let mut movies = vec![json!({"title": "Unknown Film", "rt": 70})];
        attach_cached_scores(&mut movies, Some("movie"), &serde_json::Map::new());
        assert_eq!(movies[0]["rt"], 70);
        assert!(movies[0].get("rt_score").is_none());
    }

    #[test]
    fn the_nightly_query_is_the_one_the_page_sends() {
        let q = title_meta_query(
            &json!({"title": "Dept. Q", "tmdb_id": 4, "imdb_id": " tt9 ", "year": "2025-01-01"}),
            "tv",
        );
        assert_eq!(q["title"], "Dept. Q");
        assert_eq!(q["tv"], "1");
        assert_eq!(q["tmdb_id"], "4");
        assert_eq!(q["imdb_id"], "tt9");
        assert_eq!(q["year"], "2025-01-01");
        let m = title_meta_query(&json!({"title": "Heathers"}), "movie");
        assert!(!m.contains_key("tv"));
    }

    #[test]
    fn refresh_wants_missing_old_and_old_shaped_entries_only() {
        let day = 24 * 3600;
        let now = 100 * day;
        let q = title_meta_query(&json!({"title": "Booksmart"}), "movie");
        let fresh = cache_with("movie:booksmart:", 91, now - 5 * day, 6);
        assert!(!title_meta_needs_refresh(&fresh, &q, "movie", now));
        let old = cache_with("movie:booksmart:", 91, now - 25 * day, 6);
        assert!(title_meta_needs_refresh(&old, &q, "movie", now));
        let old_shape = cache_with("movie:booksmart:", 91, now - day, 5);
        assert!(title_meta_needs_refresh(&old_shape, &q, "movie", now));
        assert!(title_meta_needs_refresh(
            &serde_json::Map::new(),
            &q,
            "movie",
            now
        ));
    }
}
