//! A small world for one spela server: the services it searches, the swarm it downloads from, its
//! folders, and the server itself, run as the real program and restarted the way systemd does it.
//! Nothing here reaches the network, the owner's files or a loudspeaker.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use librqbit::limits::LimitsConfig;
use librqbit::{
    create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, SessionOptions,
};
use serde_json::{json, Value};
use tempfile::TempDir;

pub const MIB: u64 = 1024 * 1024;
/// The films are this long, and carry the bitrate of a good 4K stream.
pub const FILM_SECS: u32 = 40;

pub const SHOW: &str = "Harbour Lights";
pub const SHOW_IMDB: &str = "tt9000001";
const SHOW_TMDB: u32 = 9_000_001;
pub const FILM: &str = "Paper Moons";
pub const FILM_IMDB: &str = "tt9000002";
const FILM_TMDB: u32 = 9_000_002;

/// What subtitles a file carries itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Subs {
    None,
    English,
    French,
}

/// How a file is packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shape {
    Mkv,
    /// An MP4 with its index at the end, as cameras and many encoders leave it.
    Mp4IndexLast,
}

/// Real video, made once by ffmpeg and kept in cargo's own folder for tests: 115 MB, or twice that.
pub fn film(subs: Subs, shape: Shape, long: bool) -> PathBuf {
    static MAKING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("films-2");
    std::fs::create_dir_all(&dir).unwrap();
    let ending = if shape == Shape::Mkv { "mkv" } else { "mp4" };
    let out = dir.join(format!("{subs:?}-{long}.{ending}"));
    if out.exists() {
        return out;
    }
    let picture = dir.join(format!("picture-{long}.mkv"));
    if !picture.exists() {
        let rate = "24M";
        let secs = if long { 2 * FILM_SECS } else { FILM_SECS };
        let new = dir.join("new.mkv");
        run(Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=1280x720:rate=24,noise=alls=60:allf=t")
            .args(["-f", "lavfi", "-i", "sine=frequency=300:sample_rate=48000"])
            .args([
                "-t",
                &FILM_SECS.to_string(),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .args([
                "-b:v", rate, "-minrate", rate, "-maxrate", rate, "-bufsize", rate,
            ])
            .args([
                "-x264-params",
                "nal-hrd=cbr:keyint=48",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(&new));
        std::fs::rename(&new, &picture).unwrap();
    }
    let srt = dir.join("lines.srt");
    let lines: String = (0..FILM_SECS)
        .map(|s| {
            format!(
                "{}\n00:00:{s:02},000 --> 00:00:{s:02},900\nLine {s} of the film itself.\n\n",
                s + 1
            )
        })
        .collect();
    std::fs::write(&srt, lines).unwrap();
    let new = dir.join(format!("new.{ending}"));
    let mut c = Command::new("ffmpeg");
    c.args(["-y", "-v", "error", "-i"]).arg(&picture);
    if subs != Subs::None {
        c.arg("-i").arg(&srt);
    }
    c.args(["-map", "0"]);
    if subs != Subs::None {
        let lang = if subs == Subs::English { "eng" } else { "fre" };
        c.args([
            "-map",
            "1",
            "-c:s",
            "srt",
            "-metadata:s:s:0",
            &format!("language={lang}"),
        ]);
    }
    run(c.args(["-c:v", "copy", "-c:a", "copy"]).arg(&new));
    std::fs::rename(&new, &out).unwrap();
    out
}

/// The same film under a title of its own, so that two copies are never the same bytes.
fn own_copy(of: &Path, title: &str) -> PathBuf {
    static MAKING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    let ending = of.extension().unwrap().to_string_lossy().into_owned();
    let stem = of.file_stem().unwrap().to_string_lossy().into_owned();
    let safe: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let out = of.with_file_name(format!("{stem}--{safe}.{ending}"));
    if !out.exists() {
        let new = of.with_file_name(format!("new-copy.{ending}"));
        run(Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(of)
            .args([
                "-map",
                "0",
                "-c",
                "copy",
                "-metadata",
                &format!("title={title}"),
            ])
            .arg(&new));
        std::fs::rename(&new, &out).unwrap();
    }
    out
}

fn run(c: &mut Command) {
    let out = c
        .stdin(Stdio::null())
        .output()
        .expect("ffmpeg is needed for these tests");
    assert!(
        out.status.success(),
        "{c:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// How a release's only seeder behaves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Swarm {
    /// 400 Mbit/s.
    Fast,
    /// So many Mbit/s.
    Slow(u32),
    /// The index says there are seeders, and nobody answers.
    Nobody,
}

/// One release as the index lists it.
pub struct Release {
    pub name: String,
    /// The files in it, and which one is the episode asked for.
    pub files: Vec<(String, PathBuf)>,
    pub wanted: usize,
    pub seeds: u32,
    pub swarm: Swarm,
}

impl Release {
    /// A release of one file.
    pub fn of(name: &str, film: PathBuf, seeds: u32, swarm: Swarm) -> Self {
        let ending = film.extension().unwrap().to_string_lossy().into_owned();
        Release {
            name: name.into(),
            files: vec![(format!("{name}.{ending}"), own_copy(&film, name))],
            wanted: 0,
            seeds,
            swarm,
        }
    }
}

#[derive(Default)]
pub struct Outside {
    /// The index's answer for `tt…:1:1` or `tt…`.
    streams: HashMap<String, Vec<Value>>,
    /// Who has a torrent, by its hash.
    peers: HashMap<[u8; 20], Vec<SocketAddr>>,
    /// External English subtitles, by `tt…:1:1` or `tt…`.
    pub subtitles: HashMap<String, String>,
    /// While set, the index answers this instead: a status and a page of HTML.
    pub index_down: Option<u16>,
    pub asked: Vec<String>,
}

pub struct World {
    pub dir: TempDir,
    pub base: String,
    pub outside: Arc<Mutex<Outside>>,
    listeners: Vec<TcpListener>,
    outside_url: String,
    server: Option<Child>,
    seeders: Vec<Arc<Session>>,
    /// Whole-file reads by ffmpeg and alass take this long, as from a slow disk.
    pub slow_reads: Duration,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

impl World {
    pub async fn new() -> World {
        // Timings mean something only while the machine is not swamped.
        static TURNS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
        let turns = TURNS
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(3)))
            .clone();
        let turn = turns.acquire_owned().await.unwrap();
        let dir = TempDir::with_prefix("spela-plays").unwrap();
        for sub in ["media", "state", "config", "bin", "seeds"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let outside = Arc::new(Mutex::new(Outside::default()));
        let outside_url = serve_outside(outside.clone()).await;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = format!(
            "server = \"127.0.0.1:{port}\"\nhost = \"127.0.0.1\"\nport = {port}\nstream_host = \"127.0.0.1\"\n\
             tmdb_api_key = \"test\"\nauto_track_chromecasts = false\nuplink_governor = false\n"
        );
        config += &format!("media_dir = {:?}\n", dir.path().join("media"));
        std::fs::write(dir.path().join("config/config.toml"), config).unwrap();
        World {
            base: format!("http://127.0.0.1:{port}"),
            dir,
            outside,
            listeners: vec![listener],
            outside_url,
            server: None,
            seeders: vec![],
            slow_reads: Duration::ZERO,
            _turn: turn,
        }
    }

    pub fn media(&self) -> PathBuf {
        self.dir.path().join("media")
    }

    /// Lists a release for an episode (`"tt9000001:1:1"`) or a film (`"tt9000002"`), and seeds it.
    pub async fn release(&mut self, of: &str, r: Release) -> Listed {
        let seeds = self
            .dir
            .path()
            .join("seeds")
            .join(format!("{}", self.seeders.len()));
        // One file: a torrent of a file. Several: a torrent of a folder.
        let root = seeds.join(&r.name);
        std::fs::create_dir_all(&root).unwrap();
        for (name, film) in &r.files {
            std::fs::hard_link(film, root.join(name)).unwrap();
        }
        let single = r.files.len() == 1;
        let what = if single {
            root.join(&r.files[0].0)
        } else {
            root.clone()
        };
        let options = CreateTorrentOptions {
            name: None,
            piece_length: Some(4 * MIB as u32),
        };
        let torrent = create_torrent(&what, options).await.unwrap();
        let hash = torrent.info_hash();
        let bps = match r.swarm {
            Swarm::Fast => Some(50_000_000),
            Swarm::Slow(mbit) => Some(mbit * 125_000),
            Swarm::Nobody => None,
        };
        let options = SessionOptions {
            disable_dht: true,
            persistence: None,
            listen_port_range: Some(17900..19900),
            enable_upnp_port_forwarding: false,
            ratelimits: LimitsConfig {
                upload_bps: bps.and_then(std::num::NonZeroU32::new),
                download_bps: None,
            },
            ..Default::default()
        };
        let session = Session::new_with_opts(root.clone(), options).await.unwrap();
        if bps.is_some() {
            let options = AddTorrentOptions {
                output_folder: Some(root.to_string_lossy().into()),
                overwrite: true,
                ..Default::default()
            };
            let t = session
                .add_torrent(
                    AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
                    Some(options),
                )
                .await;
            t.unwrap()
                .into_handle()
                .unwrap()
                .wait_until_completed()
                .await
                .unwrap();
        }
        let port = session.tcp_listen_port().unwrap();
        self.seeders.push(session);
        // The order of the files in the torrent is the folder's, not ours.
        let info =
            librqbit::torrent_from_bytes::<librqbit::ByteBufOwned>(&torrent.as_bytes().unwrap())
                .unwrap();
        let wanted = &r.files[r.wanted];
        let index = if single {
            0
        } else {
            info.info
                .iter_file_details()
                .unwrap()
                .position(|f| f.filename.to_string().unwrap() == wanted.0)
                .unwrap()
        };
        let size = std::fs::metadata(&wanted.1).unwrap().len();
        let hex = hash.as_string();
        let mut o = self.outside.lock().unwrap();
        if bps.is_some() {
            o.peers
                .insert(hash.0, vec![SocketAddr::from(([127, 0, 0, 1], port))]);
        }
        let mut title = r.name.clone();
        if !single {
            title += &format!("\n{}", wanted.0);
        }
        o.streams.entry(of.into()).or_default().push(json!({
            "name": "Torrentio\n4k",
            "title": format!("{title}\n👤 {} 💾 {:.2} MB ⚙️ TestIndex", r.seeds, size as f64 / 1e6),
            "infoHash": hex,
            "fileIdx": index,
            "behaviorHints": {"filename": wanted.0},
        }));
        Listed {
            hash: hex,
            file: wanted.1.clone(),
            index: index as u32,
        }
    }

    /// Lists another file of a torrent that is already listed: the next episode of a pack.
    pub fn also(
        &self,
        of: &str,
        like: &Listed,
        name: &str,
        file: &str,
        index: u32,
        film: &Path,
        seeds: u32,
    ) -> Listed {
        let size = std::fs::metadata(film).unwrap().len();
        self.outside.lock().unwrap().streams.entry(of.into()).or_default().push(json!({
            "name": "Torrentio\n4k",
            "title": format!("{name}\n{file}\n👤 {seeds} 💾 {:.2} MB ⚙️ TestIndex", size as f64 / 1e6),
            "infoHash": like.hash,
            "fileIdx": index,
            "behaviorHints": {"filename": file},
        }));
        Listed {
            hash: like.hash.clone(),
            file: film.into(),
            index,
        }
    }

    /// Starts the server with systemd's sockets: the port stays open while the program is away.
    pub async fn start(&mut self) {
        assert!(self.server.is_none(), "already running");
        self.write_tools();
        let d = self.dir.path();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(d.join("server.log"))
            .unwrap();
        let fd = self.listeners[0].as_raw_fd();
        let mut c = Command::new("/bin/sh");
        c.arg("-c")
            .arg("export LISTEN_PID=$$; exec \"$0\" server --host 127.0.0.1 --port \"$1\"")
            .arg(env!("CARGO_BIN_EXE_spela"))
            .arg(self.base.rsplit(':').next().unwrap())
            .env("LISTEN_FDS", "1")
            .env("HOME", d)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    d.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("SPELA_CONFIG_DIR", d.join("config"))
            .env("SPELA_STATE_DIR", d.join("state"))
            .env("SPELA_OUTSIDE", &self.outside_url)
            .env("SPELA_TRACKERS", format!("{}/announce", self.outside_url))
            .env("SPELA_FREE_MB", "900000")
            .env("SPELA_DISABLE_DHT", "1")
            .env("SPELA_BLOCKLIST_URL", "")
            .env("SPELA_TORRENT_PORT", free_port().to_string())
            .env("NO_COLOR", "1")
            .env_remove("SPELA_MEDIA_DIR")
            .env_remove("SPELA_PORT")
            .env_remove("SUBQ_API_KEY")
            .env_remove("SPELA_ANTHROPIC_API_KEY")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        // Safety: dup2 is all that runs between fork and exec.
        unsafe {
            c.pre_exec(move || match libc::dup2(fd, 3) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        self.server = Some(c.spawn().unwrap());
        let began = Instant::now();
        loop {
            let up = reqwest::Client::new()
                .get(format!("{}/status", self.base))
                .timeout(Duration::from_secs(20));
            if up.send().await.is_ok_and(|r| r.status().is_success()) {
                return;
            }
            assert!(
                began.elapsed() < Duration::from_secs(30),
                "the server does not answer:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `systemctl stop`: SIGTERM, ten seconds to finish, then SIGKILL.
    pub async fn stop(&mut self) {
        let Some(mut server) = self.server.take() else {
            return;
        };
        // Safety: a signal to a child of our own that has not been waited for.
        unsafe { libc::kill(server.id() as i32, libc::SIGTERM) };
        for _ in 0..100 {
            if server.try_wait().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        server.kill().unwrap();
        server.wait().unwrap();
    }

    pub async fn restart(&mut self) {
        self.stop().await;
        self.start().await;
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap_or_default()
    }

    /// What ffmpeg, ffprobe and alass were asked to do.
    pub fn tool_runs(&self) -> Vec<String> {
        let runs = std::fs::read_to_string(self.dir.path().join("tools.log")).unwrap_or_default();
        runs.lines().map(String::from).collect()
    }

    /// The tools spela calls, each noting its call first. Taking a track out of a film, and
    /// aligning a subtitle to it, read the whole film: on the owner's disk that is minutes.
    fn write_tools(&self) {
        use std::os::unix::fs::PermissionsExt;
        let log = self.dir.path().join("tools.log");
        let slow = self.slow_reads.as_secs_f64();
        for tool in ["ffmpeg", "ffprobe", "alass"] {
            let real = which(tool);
            let last = match (&real, tool) {
                (Some(real), _) => format!("exec {:?} \"$@\"", real),
                // Not installed here: the subtitle as it is.
                (None, "alass") => {
                    "for a; do :; done\nshift $(($# - 2))\ncp \"$1\" \"$2\"".to_string()
                }
                (None, _) => "exit 127".to_string(),
            };
            let script = format!(
                "#!/bin/sh\necho \"{tool} $*\" >> {log:?}\n\
                 case \"{tool} $*\" in\n  alass*|*'-c:s srt'*) sleep {slow} ;;\nesac\n{last}\n"
            );
            let path = self.dir.path().join("bin").join(tool);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(mut s) = self.server.take() {
            let _ = s.kill();
            let _ = s.wait();
        }
        if std::thread::panicking() {
            let log = self.log();
            let tail: Vec<&str> = log.lines().rev().take(40).collect();
            eprintln!("--- the server's last lines");
            tail.iter().rev().for_each(|l| eprintln!("{l}"));
            eprintln!(
                "--- asked outside: {:#?}",
                self.outside
                    .lock()
                    .map(|o| o.asked.clone())
                    .unwrap_or_default()
            );
        }
    }
}

/// A release in the list, by what identifies it.
#[derive(Clone, Debug)]
pub struct Listed {
    pub hash: String,
    pub file: PathBuf,
    pub index: u32,
}

fn which(tool: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(tool))
        .find(|p| p.is_file())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn serve_outside(o: Arc<Mutex<Outside>>) -> String {
    use axum::http::{StatusCode, Uri};
    use axum::response::IntoResponse;
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let o = o.clone();
        async move {
            let mut o = o.lock().unwrap();
            let (path, query) = (uri.path().to_string(), uri.query().unwrap_or("").to_string());
            if path == "/announce" {
                return announce(&o, &query).into_response();
            }
            o.asked.push(format!("{path}?{query}"));
            if path.starts_with("/torrentio.strem.fun/") {
                if let Some(status) = o.index_down {
                    let page = "<html><body>origin is unreachable</body></html>";
                    return (StatusCode::from_u16(status).unwrap(), page).into_response();
                }
                let key = path.rsplit('/').next().unwrap().trim_end_matches(".json").to_string();
                let streams = o.streams.get(&key).cloned().unwrap_or_default();
                return axum::Json(json!({ "streams": streams })).into_response();
            }
            if let Some(rest) = path.strip_prefix("/opensubtitles-v3.strem.io/subtitles/") {
                let key = rest.rsplit('/').next().unwrap().trim_end_matches(".json");
                let subs: Vec<Value> = o
                    .subtitles
                    .get(key)
                    .map(|_| json!({"id": "1", "lang": "eng", "url": format!("https://subs.test/{key}")}))
                    .into_iter()
                    .collect();
                return axum::Json(json!({ "subtitles": subs })).into_response();
            }
            if let Some(key) = path.strip_prefix("/subs.test/") {
                return o.subtitles.get(key).cloned().unwrap_or_default().into_response();
            }
            if let Some(rest) = path.strip_prefix("/api.themoviedb.org/3/") {
                if let Some(answer) = tmdb(rest, &query) {
                    return axum::Json(answer).into_response();
                }
            }
            StatusCode::NOT_FOUND.into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

fn announce(o: &Outside, query: &str) -> Vec<u8> {
    let raw = query
        .split('&')
        .find_map(|p| p.strip_prefix("info_hash="))
        .unwrap_or("");
    let mut hash = Vec::new();
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next().unwrap_or(b'0'), bytes.next().unwrap_or(b'0')];
            hash.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap_or(0));
        } else {
            hash.push(b);
        }
    }
    let peers: Vec<u8> = <[u8; 20]>::try_from(hash)
        .ok()
        .and_then(|h| o.peers.get(&h))
        .into_iter()
        .flatten()
        .flat_map(|p| match p {
            SocketAddr::V4(p) => [&p.ip().octets()[..], &p.port().to_be_bytes()[..]].concat(),
            _ => vec![],
        })
        .collect();
    let mut out = format!(
        "d8:completei1e10:incompletei0e8:intervali1800e5:peers{}:",
        peers.len()
    )
    .into_bytes();
    out.extend(peers);
    out.push(b'e');
    out
}

/// The film database's answers for the one show and the one film of this world, in its own shape.
fn tmdb(path: &str, query: &str) -> Option<Value> {
    let show = json!({
        "id": SHOW_TMDB, "name": SHOW, "original_name": SHOW, "media_type": "tv", "first_air_date": "2025-03-01",
        "original_language": "en", "origin_country": ["GB"], "popularity": 50.0, "vote_count": 900,
        "vote_average": 8.1, "poster_path": "/show.jpg", "overview": "A harbour, and its lights.", "genre_ids": [18],
    });
    let film = json!({
        "id": FILM_TMDB, "title": FILM, "original_title": FILM, "media_type": "movie", "release_date": "2024-02-02",
        "original_language": "en", "popularity": 40.0, "vote_count": 800, "vote_average": 7.7,
        "poster_path": "/film.jpg", "overview": "Moons, of paper.", "genre_ids": [18],
    });
    let asks_for = |title: &str| {
        query
            .to_lowercase()
            .replace(['+', '%'], " ")
            .contains(&title.to_lowercase()[..5])
    };
    let season = |n: u32| json!({"season_number": n, "episode_count": 3, "air_date": "2025-03-01", "name": format!("Season {n}")});
    let episode = |n: u32| {
        json!({"season_number": 1, "episode_number": n, "name": format!("Part {n}"), "runtime": 1,
               "air_date": format!("2025-03-{:02}", n), "overview": "", "vote_average": 8.0})
    };
    let show_whole = || {
        let mut s = show.clone();
        s["external_ids"] = json!({"imdb_id": SHOW_IMDB});
        s["seasons"] = json!([season(1)]);
        s["number_of_seasons"] = json!(1);
        s["number_of_episodes"] = json!(3);
        s["episode_run_time"] = json!([1]);
        s["status"] = json!("Ended");
        s["genres"] = json!([{"id": 18, "name": "Drama"}]);
        s["last_episode_to_air"] = episode(3);
        s
    };
    let film_whole = || {
        let mut f = film.clone();
        f["imdb_id"] = json!(FILM_IMDB);
        f["external_ids"] = json!({"imdb_id": FILM_IMDB});
        f["runtime"] = json!(1);
        f["status"] = json!("Released");
        f["genres"] = json!([{"id": 18, "name": "Drama"}]);
        f
    };
    let results =
        |all: Vec<&Value>| json!({"page": 1, "results": all, "total_results": 1, "total_pages": 1});
    Some(match path {
        "search/tv" => results(if asks_for(SHOW) { vec![&show] } else { vec![] }),
        "search/movie" => results(if asks_for(FILM) { vec![&film] } else { vec![] }),
        "search/multi" => results(match (asks_for(SHOW), asks_for(FILM)) {
            (true, _) => vec![&show],
            (_, true) => vec![&film],
            _ => vec![],
        }),
        p if p == format!("tv/{SHOW_TMDB}") => show_whole(),
        p if p == format!("tv/{SHOW_TMDB}/external_ids") => json!({"imdb_id": SHOW_IMDB}),
        p if p == format!("tv/{SHOW_TMDB}/season/1") => {
            json!({"season_number": 1, "episodes": [episode(1), episode(2), episode(3)]})
        }
        p if p == format!("movie/{FILM_TMDB}") => film_whole(),
        p if p == format!("movie/{FILM_TMDB}/external_ids") => json!({"imdb_id": FILM_IMDB}),
        p if p == format!("find/{SHOW_IMDB}") => json!({"tv_results": [show], "movie_results": []}),
        p if p == format!("find/{FILM_IMDB}") => json!({"tv_results": [], "movie_results": [film]}),
        _ => return None,
    })
}
