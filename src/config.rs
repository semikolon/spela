use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_server")]
    pub server: String,
    #[serde(default)]
    pub default_device: String,
    #[serde(default = "default_subtitles")]
    pub subtitles: String,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default)]
    pub tmdb_api_key: String,
    #[serde(default)]
    pub stream_host: String,
    #[serde(default = "default_media_dir")]
    pub media_dir: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_host")]
    pub host: String,
    /// Fallback IPs for Chromecast devices when mDNS discovery fails.
    /// Format: { "Device Name" = "192.168.x.x" }
    #[serde(default)]
    pub known_devices: HashMap<String, String>,
    /// Google Cast app ID for custom receiver. Leave empty to use Default Media Receiver.
    #[serde(default)]
    pub cast_app_id: String,
    /// Two-letter store code for the podcast directory (2026-11-04). It decides which
    /// national shows rank in a search, so a Swedish listener sets "se".
    #[serde(default = "default_podcast_country")]
    pub podcast_country: String,
    /// 2026-11-04: let seeding yield to other traffic on the connection, by the round
    /// trip to the outside (`src/uplink.rs`). Off = the fixed upload maximum only.
    #[serde(default = "default_true")]
    pub uplink_governor: bool,
    /// 2026-11-04: an audiobook's torrent stops seeding once it has uploaded this many
    /// times its own size (the owner's ruling: one to two times, so the swarm is not
    /// leeched from). The uplink governor decides how fast, this decides how long.
    #[serde(default = "default_book_seed_ratio")]
    pub book_seed_ratio: f64,
    /// Apr 28, 2026: Whether to send rich `Metadata::TvShow`/`Movie` in the
    /// LOAD message.  Default `false`.  When true, DMR shows a poster+title
    /// splash on top of the playback view.
    ///
    /// **Apr 29, 2026 correction**: this flag does NOT govern the persistent
    /// progress-bar overlay — that is governed by stream type (live HLS = no
    /// progress bar; VOD HLS = persistent progress bar).  Earlier commit
    /// messages and comments framed this as the cause of the persistent
    /// overlay; that was wrong.  For overlay-free playback set
    /// `vod_manifest_padded = false` regardless of this flag's value.
    /// Full case study: spela CLAUDE.md § "DMR overlay is stream-type-dependent,
    /// not metadata-dependent".
    #[serde(default)]
    pub rich_metadata_in_load: bool,
    /// Apr 28, 2026 [EXPERIMENTAL — superseded]: Append `#EXT-X-ENDLIST` to
    /// the playlist response while the playlist is still being written.
    /// Side effect: Shaka chases the moving end marker, current_time
    /// inflates, HWM saves corrupt.
    ///
    /// **Apr 29, 2026 correction**: this never produced "auto-hide controls"
    /// — it just flipped the stream type from live to VOD, which on DMR
    /// adds a persistent progress-bar overlay (the opposite of what was
    /// wanted).  Functionally a redundant subset of `vod_manifest_padded`
    /// and should be removed in a future cleanup pass.  See spela CLAUDE.md
    /// § "DMR overlay is stream-type-dependent, not metadata-dependent".
    #[serde(default)]
    pub experimental_endlist_hack: bool,
    /// Apr 29, 2026: VOD-style manifest with predicted full duration + ENDLIST
    /// upfront, plus long-polled segment serving for not-yet-written segments.
    /// Receiver sees a complete VOD playlist with honest total duration so
    /// `current_time` doesn't inflate and HWM saves stay accurate.
    ///
    /// **Default `true` since 2026-06-29.**  Earlier default `false` was chosen
    /// for the overlay-free DMR experience, but that left every non-Bypass play
    /// (torrent sources, which transcode ~4.5x ahead of realtime) serving a bare
    /// LIVE playlist — and browser hls.js / native Safari / Chromecast all chase
    /// the racing live edge and stall ~15s in. Padding to a full-duration VOD
    /// manifest with ENDLIST is the fix (player treats it as VOD, starts at 0).
    /// Trade-off accepted: Chromecast DMR now renders a progress-bar overlay
    /// (irrelevant to the browser/phone path, which has its own scrubber, and a
    /// reasonable affordance for VOD anyway).  Full case study: spela CLAUDE.md
    /// § "DMR overlay is stream-type-dependent, not metadata-dependent".
    ///
    /// Two-part implementation contract:
    ///   1. `handle_hls_playlist` parses ffmpeg's actual playlist, computes
    ///      avg EXTINF from emitted segments, predicts total = ceil(remaining
    ///      duration / avg) + 2-buffer, pads with placeholder segment names,
    ///      appends EXT-X-ENDLIST.
    ///   2. `handle_hls_segment` long-polls (up to 28s, < typical receiver
    ///      HTTP timeout) for not-yet-written segments.  Receiver retries
    ///      are absorbed by the wait loop; it serves 200 OK as soon as
    ///      ffmpeg writes the segment, or 503 Retry-After if it never
    ///      appears.
    #[serde(default)]
    pub vod_manifest_padded: bool,
    /// Apr 30, 2026 (security audit H2): additional Host-header values
    /// accepted by the allowlist middleware. Loopback (`localhost`,
    /// `127.0.0.1`), the canonical fleet hostname `media-server.lan`, and
    /// `stream_host` (if non-empty) are always allowed; this list adds
    /// custom hostnames for non-default deployments (Tailscale IPs, custom
    /// LAN aliases, etc.). Each entry is the bare hostname or IP — port is
    /// stripped from the incoming Host header before comparison.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// A name to answer to on the home network without any router setting:
    /// `"spela"` makes phones and TVs find this server at `spela.local`.
    /// Empty (the default) announces nothing.
    #[serde(default)]
    pub announce_name: String,
    /// A TV to offer as a play target, over DLNA: its description address, e.g.
    /// `http://192.168.1.60:9197/dmr` (Samsung). Empty (the default): none.
    #[serde(default)]
    pub dlna_tv: String,
    /// What the play-target list calls that TV.
    #[serde(default)]
    pub dlna_tv_name: String,
    /// Command that runs `helpers/appletv.py`, to keep a list of what is
    /// streamed on an Apple TV. Empty (the default): the feature is off.
    #[serde(default)]
    pub appletv_helper: Vec<String>,
    /// Stop uploading a torrent within a minute of it finishing, instead of
    /// sharing it until it has been watched. Uploading during the download goes
    /// on. Default off.
    #[serde(default)]
    pub stop_upload_when_done: bool,
    /// URL of a renderer's `/watch` endpoint: a small computer beside a TV
    /// that fetches the stream from spela and decodes it itself (the kiosk
    /// daemon in the companion kiosk project is one). When set, the web remote
    /// offers it as a play target, and `/play target=renderer` POSTs
    /// `{title, magnet?, file_index?, library?}` here; the renderer then asks
    /// spela for the stream with `target=vlc`. Unset or empty hides the target
    /// and makes `/play target=renderer` return an error. The older key
    /// `shannon_watch_url` is still read.
    #[serde(default, alias = "shannon_watch_url")]
    pub renderer_watch_url: Option<String>,
    /// The name the web remote shows for the renderer target.
    #[serde(default = "default_renderer_name")]
    pub renderer_name: String,
    /// May 13, 2026 (v3.5.0 HLS cache): maximum bytes of transcoded HLS sets
    /// kept on disk for cache-hit fast resume. When the cache exceeds this,
    /// LRU eviction runs (`hls_cache::prune_cache_to_fit`). 20 GB = ~60
    /// average-size episodes at the current 1080p+480p ladder. Set to 0 to
    /// disable the cache (fills are skipped + hits never recorded).
    #[serde(default = "default_hls_cache_cap_mb")]
    pub hls_cache_cap_mb: u64,
    /// v3.6.0 Local Library Streaming (server-side): extra roots on THIS
    /// host scanned for pre-existing media, IN ADDITION to `media_dir`.
    /// Searched AFTER `media_dir` (media_dir match wins — no LAN hop).
    /// Tilde-expanded via `library_dirs()`. See
    /// `docs/LOCAL_LIBRARY_STREAMING_PLAN.md`.
    #[serde(default)]
    pub library_dirs: Vec<String>,
    /// v3.6.0 (server-side): base URLs of remote `spela serve-library`
    /// origins queried ONLY when no local match is found, e.g.
    /// `["http://192.168.4.X:7891"]`. Operator-config allowlist (the
    /// server only ever fetches an origin it was explicitly given).
    #[serde(default)]
    pub remote_origins: Vec<String>,
    /// v3.6.0 (library-host side): port `spela serve-library` listens on.
    #[serde(default = "default_library_serve_port")]
    pub library_serve_port: u16,
    /// v3.8.0 (library-host side): ntfy base URL for serve-library drive-
    /// state transition alerts (e.g. drive disappeared / came back). Empty
    /// (the default) disables alerts; set it to an ntfy topic URL to get them.
    /// Best-effort POST — if the daemon can't reach ntfy it logs WARN
    /// once and continues serving; it never crashes on a failed alert.
    #[serde(default = "default_library_ntfy_url")]
    pub library_ntfy_url: String,
    /// 2026-07-06 (source racing, local-only — no debrid): when the top-ranked
    /// torrent pick has a WEAK swarm (`seeds < race_seed_threshold`), spela adds
    /// the top `race_max_sources` releases to the shared librqbit session and
    /// races them — the first to deliver real pieces wins, the losers are
    /// stopped + deleted. The winner flows through the normal play path
    /// (`AlreadyManaged` continues its head start). Gated on a weak swarm (not
    /// always-on) to keep the extra concurrent peer connections scoped to the
    /// slow cases that need rescuing, rather than adding NIC load to every play
    /// (relevant after the 2026-07-05 e1000e NIC-hang fix). `false` = today's
    /// single-source behavior, zero regression. Local Bypass plays never race
    /// (the local file is already instant).
    /// Legacy setting, retained for config compatibility. Completion now offers
    /// the next episode in the remote; it never mutates VLC's playlist.
    #[serde(default)]
    pub vlc_autoqueue_next: bool,
    #[serde(default = "default_true")]
    pub race_sources_enabled: bool,
    /// Race only when the top pick's reported seed count is below this. Default
    /// 100 catches the "slow-but-work" swarms (Sicario ~78, Naked ~38) plus the
    /// truly-dead ones, while skipping healthy high-seed blockbusters that
    /// already start fast. Torrentio seed counts are stale/optimistic, so this
    /// is a coarse gate; the race itself is the real empirical delivery test.
    #[serde(default = "default_race_seed_threshold")]
    pub race_seed_threshold: u32,
    /// How many top-ranked releases to race (including the top pick). 2 keeps
    /// the concurrent-download + peer-connection load bounded.
    #[serde(default = "default_race_max_sources")]
    pub race_max_sources: usize,
    /// Max seconds to wait for a race winner before falling back to the
    /// original top pick (then `handle_play`'s existing fail-fast + auto-retry
    /// takes over as today).
    #[serde(default = "default_race_timeout_secs")]
    pub race_timeout_secs: u64,
    /// 2026-07-13 (watch-tracker slice 5): auto-detect what's playing on the
    /// house Chromecasts (incl. non-spela apps) so it can be tracked. READ-ONLY
    /// polling; externally-detected sessions are STAGED for Fredrik to confirm
    /// on his next UI load (other people in the household watch these TVs too), never auto-marked.
    #[serde(default = "default_true")]
    pub auto_track_chromecasts: bool,
    /// Poll cadence in seconds (media state changes slowly; the server's the router,
    /// keep it light).
    #[serde(default = "default_auto_track_poll_secs")]
    pub auto_track_poll_secs: u64,
    /// Which devices to poll. Empty = the configured `known_devices` ∪
    /// `default_device` (audio-only sessions are skipped by the Movie/TvShow
    /// metadata filter regardless).
    #[serde(default)]
    pub auto_track_devices: Vec<String>,
    /// 2026-07-14: free MDBList API key (mdblist.com/preferences) → live RT
    /// critic + audience scores + the RT deep link for movies AND TV, on the
    /// search card + To-Watch. Empty = no RT enrichment (falls back to the
    /// curated watchlist scores + TMDB rating). The de-facto RT-for-TV source.
    #[serde(default)]
    pub mdblist_api_key: String,
}

fn default_server() -> String {
    "localhost:7890".into()
}
fn default_subtitles() -> String {
    "en".into()
}
fn default_quality() -> String {
    "1080p".into()
}
fn default_media_dir() -> String {
    "~/media".into()
}
fn default_book_seed_ratio() -> f64 {
    2.0
}

fn default_podcast_country() -> String {
    "us".to_string()
}

fn default_port() -> u16 {
    7890
}
fn default_host() -> String {
    "0.0.0.0".into()
}
fn default_hls_cache_cap_mb() -> u64 {
    // v3.7.9: ENABLED. The cache-HIT short-circuit in `do_play` is wired
    // (the synthetic-vs-multivariant-master blocker was resolved — spela
    // serves the cached real multi-variant master unchanged via the
    // dedicated `/hls_cache/{key}/{file}` route). 12 GiB ≈ a movie-night's
    // worth of recent replays/resumes (~2-3 full 1080p movies or many
    // more episodes); `prune_cache_to_fit` LRU-evicts oldest beyond this
    // so it's a self-maintaining ceiling, not unbounded growth. Sized
    // conservatively vs the server's documented disk-pressure sensitivity
    // (host also runs the 10 GB media cap + 20 GB free-space floor).
    // Tunable per-host via `hls_cache_cap_mb` in config.toml.
    12288
}
fn default_library_serve_port() -> u16 {
    7891
}
fn default_library_ntfy_url() -> String {
    // No alerts unless configured: set `library_ntfy_url` to an ntfy topic
    // URL (for example `http://ntfy.lan:8099/spela-library-alerts`).
    String::new()
}
fn default_renderer_name() -> String {
    "Renderer TV".into()
}
fn default_true() -> bool {
    true
}
fn default_race_seed_threshold() -> u32 {
    100
}
fn default_race_max_sources() -> usize {
    2
}
fn default_race_timeout_secs() -> u64 {
    15
}
fn default_auto_track_poll_secs() -> u64 {
    60
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: default_server(),
            vlc_autoqueue_next: false,
            default_device: String::new(),
            subtitles: default_subtitles(),
            quality: default_quality(),
            tmdb_api_key: String::new(),
            stream_host: String::new(),
            media_dir: default_media_dir(),
            port: default_port(),
            host: default_host(),
            known_devices: HashMap::new(),
            cast_app_id: String::new(),
            podcast_country: default_podcast_country(),
            uplink_governor: true,
            book_seed_ratio: default_book_seed_ratio(),
            rich_metadata_in_load: false,
            experimental_endlist_hack: false,
            // Default `true` since 2026-06-29: with it `false`, non-Bypass plays
            // (torrent sources transcoded ~4.5x ahead of realtime) serve a bare
            // LIVE playlist (no ENDLIST). Browser hls.js, native Safari, and
            // Chromecast all then apply live-streaming heuristics — start at the
            // live edge and chase it — but that "edge" races forward at 4.5x, so
            // every player plays ~15s then stalls and never recovers. Padding to
            // a full-duration VOD manifest with ENDLIST makes the stream
            // indistinguishable from a complete (Bypass/movie) play, which works.
            // `build_padded_vod_manifest`'s `had_endlist` guard makes this a no-op
            // for already-complete playlists, so the movie path is untouched.
            vod_manifest_padded: true,
            allowed_hosts: Vec::new(),
            announce_name: String::new(),
            dlna_tv: String::new(),
            dlna_tv_name: String::new(),
            appletv_helper: Vec::new(),
            stop_upload_when_done: false,
            renderer_watch_url: None,
            renderer_name: default_renderer_name(),
            hls_cache_cap_mb: default_hls_cache_cap_mb(),
            library_dirs: Vec::new(),
            remote_origins: Vec::new(),
            library_serve_port: default_library_serve_port(),
            library_ntfy_url: default_library_ntfy_url(),
            race_sources_enabled: default_true(),
            race_seed_threshold: default_race_seed_threshold(),
            race_max_sources: default_race_max_sources(),
            race_timeout_secs: default_race_timeout_secs(),
            auto_track_chromecasts: default_true(),
            auto_track_poll_secs: default_auto_track_poll_secs(),
            auto_track_devices: Vec::new(),
            mdblist_api_key: String::new(),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let config_path = Self::config_path();
        let mut config: Config = if config_path.exists() {
            toml::from_str(&std::fs::read_to_string(&config_path)?)?
        } else {
            Config::default()
        };
        if config.tmdb_api_key.is_empty() {
            if let Ok(key) = std::env::var("TMDB_API_KEY") {
                config.tmdb_api_key = key;
            }
        }
        if config.mdblist_api_key.is_empty() {
            if let Ok(key) = std::env::var("MDBLIST_API_KEY") {
                config.mdblist_api_key = key;
            }
        }
        // 2026-07-04: env overrides so a SECOND (test) spela instance can run
        // alongside production WITHOUT clobbering it — its own port + media dir
        // (⇒ its own `media_dir/transcoded_hls`, so `do_cleanup`'s wipe never
        // touches the live instance's HLS) + its own state dir (see
        // `state_dir()`). This is what makes "barrage of cast tests while
        // Fredrik watches on the main instance" safe. Unset in production.
        if let Ok(p) = std::env::var("SPELA_PORT") {
            if let Ok(p) = p.parse::<u16>() {
                config.port = p;
            }
        }
        if let Ok(m) = std::env::var("SPELA_MEDIA_DIR") {
            config.media_dir = m;
        }
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let config_path = Self::config_path();
        if let Some(parent) = config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(config_path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// True if this looks like a first run (no config file or no default device).
    #[allow(dead_code)]
    pub fn needs_setup(&self) -> bool {
        self.default_device.is_empty()
    }

    pub fn config_path() -> PathBuf {
        // Use ~/.config/spela/ on all platforms (including macOS) so the same
        // config file works whether spela runs as a Linux daemon or a macOS CLI.
        // `dirs::config_dir()` resolves to ~/Library/Application Support on macOS,
        // which silently hides an existing ~/.config/spela/config.toml and makes
        // the CLI fall back to the default `localhost:7890` server address.
        // `SPELA_CONFIG_DIR` override, matching the existing SPELA_STATE_DIR /
        // SPELA_MEDIA_DIR convention. Two uses: an isolated second instance, and TESTS —
        // `following.json`, `recommendations.json` and `show_notes.json` all derive their
        // location from this one function, so without an override none of them could be
        // exercised without writing to Fredrik's real config. That is precisely why
        // following.rs carried a user-data MIGRATION with zero tests.
        if let Ok(d) = std::env::var("SPELA_CONFIG_DIR") {
            if !d.trim().is_empty() {
                return PathBuf::from(d).join("config.toml");
            }
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("~"))
            .join(".config")
            .join("spela")
            .join("config.toml")
    }

    pub fn media_dir(&self) -> PathBuf {
        let expanded = self
            .media_dir
            .replace('~', &dirs::home_dir().unwrap_or_default().to_string_lossy());
        PathBuf::from(expanded)
    }

    /// v3.6.0: tilde-expanded extra library roots (server-side scan).
    /// Order preserved; callers scan `media_dir()` FIRST then these.
    pub fn library_dirs(&self) -> Vec<PathBuf> {
        let home = dirs::home_dir().unwrap_or_default();
        self.library_dirs
            .iter()
            .map(|d| PathBuf::from(d.replace('~', &home.to_string_lossy())))
            .collect()
    }

    pub fn state_dir() -> PathBuf {
        // 2026-07-04: `SPELA_STATE_DIR` override lets a test instance keep its
        // own state.json / last_search / resume_positions, so it never clobbers
        // the production instance's `current` stream. Unset in production.
        if let Ok(d) = std::env::var("SPELA_STATE_DIR") {
            let home = dirs::home_dir().unwrap_or_default();
            return PathBuf::from(d.replace('~', &home.to_string_lossy()));
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".spela")
    }

    /// Auto-detect a routable local IP fallback for `stream_host`.
    /// Doesn't send any data — just checks which local address the OS would use.
    pub fn detect_stream_host_fallback() -> Option<String> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("8.8.8.8:80").ok()?;
        Some(socket.local_addr().ok()?.ip().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_needs_setup() {
        let config = Config::default();
        assert!(config.needs_setup()); // default_device is empty
    }

    #[test]
    fn test_config_with_device_doesnt_need_setup() {
        let mut config = Config::default();
        config.default_device = "My TV".into();
        assert!(!config.needs_setup());
    }

    #[test]
    fn test_config_roundtrip_toml() {
        let mut config = Config::default();
        config.default_device = "Living Room".into();
        config.tmdb_api_key = "test-key".into();
        config.stream_host = "media.local".into();
        config.known_devices.insert("TV".into(), "10.0.0.50".into());

        let toml_str = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();

        assert_eq!(parsed.default_device, "Living Room");
        assert_eq!(parsed.tmdb_api_key, "test-key");
        assert_eq!(parsed.stream_host, "media.local");
        assert_eq!(parsed.known_devices.get("TV").unwrap(), "10.0.0.50");
    }

    #[test]
    fn test_config_from_minimal_toml() {
        // A config with just a TMDB key — everything else defaults
        let toml_str = r#"tmdb_api_key = "abc123""#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tmdb_api_key, "abc123");
        assert_eq!(config.port, 7890);
        assert!(config.default_device.is_empty());
        assert!(config.known_devices.is_empty());
    }

    #[test]
    fn test_config_known_devices_toml() {
        let toml_str = r#"
default_device = "Living Room TV"

[known_devices]
"Living Room TV" = "192.168.1.50"
"Bedroom TV" = "192.168.1.51"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.known_devices.len(), 2);
        assert_eq!(
            config.known_devices.get("Living Room TV").unwrap(),
            "192.168.1.50"
        );
    }

    #[test]
    fn no_deployment_address_is_a_default() {
        // A fresh install alerts nowhere and offers no renderer until its
        // own config names them.
        let config: Config = toml::from_str("").unwrap();
        assert!(config.library_ntfy_url.is_empty());
        assert!(config.renderer_watch_url.is_none());
        assert_eq!(config.renderer_name, "Renderer TV");
    }

    #[test]
    fn the_renderer_url_is_still_read_under_its_older_key() {
        let config: Config =
            toml::from_str(r#"shannon_watch_url = "http://192.168.1.30:8080/watch""#).unwrap();
        assert_eq!(
            config.renderer_watch_url.as_deref(),
            Some("http://192.168.1.30:8080/watch")
        );
    }

    #[test]
    fn test_detect_stream_host_fallback() {
        // Should return a non-loopback IP on any machine with network
        let ip = Config::detect_stream_host_fallback();
        if let Some(ip) = ip {
            assert!(!ip.is_empty());
            assert!(!ip.starts_with("127.")); // not loopback
        }
        // On CI without network, None is acceptable
    }

    #[test]
    fn test_media_dir_tilde_expansion() {
        let config = Config {
            media_dir: "~/media".into(),
            ..Config::default()
        };
        let expanded = config.media_dir();
        assert!(!expanded.to_string_lossy().contains('~'));
        assert!(expanded.to_string_lossy().contains("media"));
    }

    #[test]
    fn test_media_dir_absolute_path() {
        let config = Config {
            media_dir: "/tmp/spela-media".into(),
            ..Config::default()
        };
        assert_eq!(config.media_dir().to_string_lossy(), "/tmp/spela-media");
    }

    #[test]
    fn test_config_empty_toml() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.default_device.is_empty());
        assert_eq!(config.port, 7890);
        assert_eq!(config.server, "localhost:7890");
    }

    #[test]
    fn test_config_cast_app_id_default_empty() {
        let config = Config::default();
        assert!(config.cast_app_id.is_empty()); // uses Default Media Receiver when empty
    }

    #[test]
    fn test_rich_metadata_in_load_defaults_off() {
        // Apr 28, 2026 (Apr 29 corrected): Default OFF.  When ON, DMR adds
        // a poster+title splash on top of the playback view; the persistent
        // progress-bar overlay is governed by stream type (live vs VOD HLS),
        // not by this flag — see spela CLAUDE.md § "DMR overlay is
        // stream-type-dependent".  Flip to true once a Custom Receiver is
        // registered with the Cast SDK Developer Console.
        let config = Config::default();
        assert!(
            !config.rich_metadata_in_load,
            "Default must be OFF — opt-in to the poster splash deliberately"
        );
    }

    #[test]
    fn test_rich_metadata_in_load_back_compat_on_old_toml() {
        // Pre-Apr-28 config files don't have rich_metadata_in_load. Adding
        // a new field must not break existing deployments — serde default.
        let toml_str = r#"
default_device = "Living Room TV"
tmdb_api_key = "abc"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(
            !config.rich_metadata_in_load,
            "missing field must default to false"
        );
    }

    #[test]
    fn test_rich_metadata_in_load_roundtrip() {
        let mut config = Config::default();
        config.rich_metadata_in_load = true;
        let s = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&s).unwrap();
        assert!(parsed.rich_metadata_in_load);
    }

    #[test]
    fn test_config_path_uses_xdg_on_all_platforms() {
        // Regression: dirs::config_dir() returns ~/Library/Application Support on macOS,
        // which silently hid the real ~/.config/spela/config.toml and made the CLI fall
        // back to server="localhost:7890". The CLI and the Linux server must read the
        // same file regardless of which OS spela is running on.
        let path = Config::config_path();
        let s = path.to_string_lossy().replace('\\', "/");
        assert!(s.ends_with("/.config/spela/config.toml"), "got {s}");
        assert!(
            !s.contains("Library/Application Support"),
            "config path must not resolve into macOS Application Support: {s}"
        );
    }
}
