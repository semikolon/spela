use anyhow::Result;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// The H.264 encoder this machine's ffmpeg actually has, best first.
///
/// 2026-11-03: every re-encode path was written for the server's GTX 1650 and
/// hard-codes `h264_nvenc`. A spela on a Mac has no NVENC, so any play that
/// needed a re-encode (subtitle burn-in, intro clip, a seek, any Chromecast
/// play) produced zero segments and fell through to the next source — which
/// is why a Mac-local spela kept picking 720p over a perfectly good 1080p.
/// The call sites keep their NVENC arguments; `adapt_h264_encoder_args`
/// rewrites them for whatever encoder `ffmpeg -encoders` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H264Encoder {
    Nvenc,
    VideoToolbox,
    X264,
}

/// Pick from the text of `ffmpeg -hide_banner -encoders`.
pub fn pick_h264_encoder(encoders_listing: &str) -> H264Encoder {
    let has = |name: &str| {
        encoders_listing
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(name))
    };
    if has("h264_nvenc") {
        H264Encoder::Nvenc
    } else if has("h264_videotoolbox") {
        H264Encoder::VideoToolbox
    } else {
        H264Encoder::X264
    }
}

/// Probed once per process. A failed probe keeps NVENC, the historical
/// behaviour, so a broken `ffmpeg -encoders` cannot change the server's output.
pub fn h264_encoder() -> H264Encoder {
    static ENCODER: std::sync::OnceLock<H264Encoder> = std::sync::OnceLock::new();
    *ENCODER.get_or_init(|| {
        let picked = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .ok()
            .map(|o| pick_h264_encoder(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(H264Encoder::Nvenc);
        tracing::info!("H.264 encoder for re-encodes: {:?}", picked);
        picked
    })
}

/// Rewrite NVENC arguments for `enc`. NVENC-only options are `-preset pN`
/// (and its per-stream form `-preset:v:N`) and `-cq N`; VideoToolbox rejects
/// `-cq` outright ("Unrecognized option"), so it becomes `-q:v 65`, and
/// libx264 takes `-crf` with the same scale. Profile, level, bitrate, GOP and
/// pixel-format options are shared by all three and pass through untouched.
pub fn adapt_h264_encoder_args(args: Vec<String>, enc: H264Encoder) -> Vec<String> {
    if enc == H264Encoder::Nvenc {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        if a == "h264_nvenc" {
            out.push(match enc {
                H264Encoder::VideoToolbox => "h264_videotoolbox".into(),
                _ => "libx264".into(),
            });
        } else if a == "-preset" || a.starts_with("-preset:") {
            let value = it.next().unwrap_or_default();
            let nvenc_preset = value.len() == 2 && value.starts_with('p');
            match (enc, nvenc_preset) {
                (H264Encoder::VideoToolbox, true) => {} // no presets; drop the pair
                (H264Encoder::X264, true) => {
                    out.push(a);
                    out.push("veryfast".into());
                }
                _ => {
                    out.push(a);
                    out.push(value);
                }
            }
        } else if a == "-cq" {
            let value = it.next().unwrap_or_default();
            match enc {
                H264Encoder::VideoToolbox => {
                    out.push("-q:v".into());
                    out.push("65".into());
                }
                _ => {
                    out.push("-crf".into());
                    out.push(value);
                }
            }
        } else {
            out.push(a);
        }
    }
    out
}

/// Apr 30, 2026: scan ffmpeg's stderr log for symptoms of source-file
/// corruption (Hijack S02E05 MeGusta incident class). Returns Some(reason)
/// if any of three signals is present, None if the log is clean.
///
/// Three signals (per Apr 29 incident in CLAUDE.md § "Corrupt source files
/// defeat auto-recast — wedge isn't on the receiver"):
///   1. `invalid as first byte of an EBML number` — Matroska container
///      corruption; ffmpeg's parser hit a byte outside the EBML alphabet.
///   2. `Could not find ref with POC` — HEVC reference-frame missing,
///      decoder can't reconstruct subsequent frames.
///   3. `dup=N` on a final summary line where N > 100 — NVENC silently
///      duplicated >100 frames, almost always because of (1) or (2)
///      upstream corrupting the input pipeline. Threshold tuned at 100
///      to avoid false positives from normal decode hiccups (a few dropped
///      frames at scene changes is fine).
///
/// Used by `do_cleanup` to mark the source path in `AppState.corrupt_files`,
/// so subsequent Local Bypass scans skip the broken file instead of looping
/// the same recast→broken-frames→recast cycle the Apr 29 incident exhibited.
pub fn inspect_ffmpeg_log_for_corruption(log: &str) -> Option<&'static str> {
    if log.contains("invalid as first byte of an EBML number") {
        return Some("Matroska container corruption (EBML parse error)");
    }
    if log.contains("Could not find ref with POC") {
        return Some("HEVC reference frame missing (decoder couldn't reconstruct)");
    }
    // dup=N on a summary line. Walk recent lines (the summary's near the end)
    // and find the first dup= occurrence. Threshold: N > 100.
    for line in log.lines().rev().take(50) {
        if let Some(idx) = line.find("dup=") {
            let after = &line[idx + 4..];
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = num_str.parse::<u32>() {
                if n > 100 {
                    return Some("excessive frame duplication (NVENC fill from missing refs)");
                }
            }
            return None; // first dup= we hit is the load-bearing one
        }
    }
    None
}

/// Apr 29, 2026: rotate `ffmpeg.log` ring-buffer style before truncating.
///
/// Both `transcode()` and `transcode_hls()` open `~/.spela/ffmpeg.log` with
/// `File::create`, which truncates to zero. That destroyed the previous
/// stream's diagnostic data the moment the next stream started. The Apr 28
/// H.264 5-min freeze was unrecoverable post-mortem because I started a
/// HEVC stream right after, overwriting the log.
///
/// Ring keeps the last 5 logs:
///   `ffmpeg.log` (current write target — about to be truncated)
///   `ffmpeg.log.1` (most recent past)
///   ...
///   `ffmpeg.log.5` (oldest kept; next rotation deletes it)
///
/// Best-effort: any rename/remove failure is logged but doesn't stop the
/// caller — log preservation is a debugging aid, not a correctness path.
pub fn rotate_ffmpeg_log(current: &Path) {
    // A fresh host has no `~/.spela/`; without it File::create fell back to
    // /tmp/spela-ffmpeg.log, which no rotation reaches, so each play erased
    // the last one's evidence (the Mac's failed 1080p plays, 2026-11-02).
    if let Some(dir) = current.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if !current.exists() {
        return;
    }
    const KEEP: usize = 5;
    // Drop the oldest if it exists, then shift each .N to .N+1.
    let with_n = |n: usize| -> PathBuf {
        let mut p = current.as_os_str().to_os_string();
        p.push(format!(".{n}"));
        PathBuf::from(p)
    };
    let oldest = with_n(KEEP);
    if oldest.exists() {
        let _ = std::fs::remove_file(&oldest);
    }
    for n in (1..KEEP).rev() {
        let src = with_n(n);
        let dst = with_n(n + 1);
        if src.exists() {
            if let Err(e) = std::fs::rename(&src, &dst) {
                tracing::warn!("rotate_ffmpeg_log: rename {src:?}→{dst:?} failed: {e}");
            }
        }
    }
    let dst = with_n(1);
    if let Err(e) = std::fs::rename(current, &dst) {
        tracing::warn!("rotate_ffmpeg_log: rename {current:?}→{dst:?} failed: {e}");
    }
}

/// Shift all timestamps in an SRT file by `-offset_seconds`, writing the
/// result to a new file. Subtitle entries that end before time 0 are
/// dropped (their entire duration lies before the seek point), and
/// entries that straddle 0 are clamped to start at 0.
///
/// Why this exists: `ffmpeg -ss N -i input -vf subtitles=sub.srt` uses a
/// fast input seek (decodes from offset N), and ffmpeg's default behavior
/// is to RESET output timestamps to start at 0. The `subtitles=` filter
/// reads the SRT file with source-time stamps (entry for source time 0
/// says "show this at time 0") and matches those against the filter's
/// frame timestamps — which, with fast input seek + default timestamp
/// handling, are the RESET output timestamps (0, 1, 2...). So subtitle
/// "for source time 0" overlays on frame "source time N" content → every
/// subtitle appears at the wrong moment, specifically shifted by N
/// seconds.
///
/// Fix: before invoking ffmpeg with a seek offset, physically shift the
/// SRT file so that the entry for "source time N" now says "time 0". The
/// filter matches shifted SRT against reset PTS, timing is correct.
///
/// Alternative approaches considered and rejected:
/// - `-copyts`: preserves source PTS through filter, but then output PTS
///   starts at N (not 0), which breaks HLS / Chromecast expectations.
/// - `-output_ts_offset -N`: attempts to subtract N at the muxer, but
///   interacts poorly with the HLS muxer's segment timestamp math and
///   produces inconsistent segment durations.
/// - Output seek (`-i input -ss N` instead of `-ss N -i input`): correct
///   subtitle timing but 30× slower (decodes + discards everything before N).
/// - `ffmpeg -itsoffset -N -i sub.srt` preprocess pass: works, but
///   introduces a second ffmpeg invocation per play. The Rust shifter
///   below is ~50 lines, no ffmpeg dependency, fully unit-testable.
///
/// Returns the number of subtitle entries written to the output file.
/// Apr 15, 2026 fix for the "subtitles out of sync on resume" regression.
pub fn shift_srt(input: &Path, output: &Path, offset_seconds: f64) -> Result<usize> {
    let content = std::fs::read_to_string(input)?.replace("\r\n", "\n"); // Normalize CRLF → LF (OpenSubtitles often uses Windows line endings)
    let mut result = String::new();
    let mut kept = 0usize;
    let mut new_index = 1usize;

    for raw_block in content.split("\n\n") {
        let block = raw_block.trim_end_matches('\n');
        if block.is_empty() {
            continue;
        }
        let lines: Vec<&str> = block.lines().collect();
        // An SRT entry has at least 3 lines: index, timestamps, text.
        // Some SRT files omit the leading blank line (BOM / single-space
        // separators), so we allow the first numeric line to be absent.
        let (ts_line_idx, text_start_idx) = if lines.len() >= 3 && lines[0].parse::<u32>().is_ok() {
            (1, 2)
        } else if lines.len() >= 2 && lines[0].contains(" --> ") {
            (0, 1)
        } else {
            continue;
        };

        let Some((start, end)) = parse_srt_timestamp_line(lines[ts_line_idx]) else {
            continue;
        };
        let new_start = start - offset_seconds;
        let new_end = end - offset_seconds;
        if new_end < 0.0 {
            // Entry ends before the seek point — drop it entirely.
            continue;
        }
        let clamped_start = new_start.max(0.0);
        let new_ts_line = format_srt_timestamp_line(clamped_start, new_end);

        result.push_str(&new_index.to_string());
        result.push('\n');
        result.push_str(&new_ts_line);
        result.push('\n');
        for text_line in &lines[text_start_idx..] {
            result.push_str(text_line);
            result.push('\n');
        }
        result.push('\n');
        new_index += 1;
        kept += 1;
    }

    std::fs::write(output, result)?;
    Ok(kept)
}

fn parse_srt_timestamp_line(line: &str) -> Option<(f64, f64)> {
    let parts: Vec<&str> = line.split(" --> ").collect();
    if parts.len() != 2 {
        return None;
    }
    Some((
        parse_srt_timestamp(parts[0].trim())?,
        parse_srt_timestamp(parts[1].trim())?,
    ))
}

/// Parse `HH:MM:SS,mmm` → total seconds as f64.
fn parse_srt_timestamp(s: &str) -> Option<f64> {
    // Split on ':' then ',' to get [H, M, S, mmm].
    let first: Vec<&str> = s.splitn(3, ':').collect();
    if first.len() != 3 {
        return None;
    }
    let h: u64 = first[0].parse().ok()?;
    let m: u64 = first[1].parse().ok()?;
    let sec_ms: Vec<&str> = first[2].splitn(2, ',').collect();
    if sec_ms.len() != 2 {
        return None;
    }
    let s: u64 = sec_ms[0].parse().ok()?;
    let ms: u64 = sec_ms[1].parse().ok()?;
    Some(h as f64 * 3600.0 + m as f64 * 60.0 + s as f64 + ms as f64 / 1000.0)
}

fn format_srt_timestamp_line(start: f64, end: f64) -> String {
    format!(
        "{} --> {}",
        format_srt_timestamp(start),
        format_srt_timestamp(end)
    )
}

fn format_srt_timestamp(t: f64) -> String {
    let clamped = t.max(0.0);
    let total_ms = (clamped * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1000) % 60;
    let ms = total_ms % 1000;
    format!("{:02}:{:02}:{:02},{:03}", h, m, s, ms)
}

/// Decide which subtitle file ffmpeg's `subtitles=` filter should read,
/// applying the SRT shift when a seek offset is active. Extracted as a
/// pure helper so unit tests can verify the four-way decision tree
/// without running ffmpeg. Apr 15, 2026 regression guard.
///
/// Decision table:
///
///   input subtitles | seek_to       | output
///   ----------------+---------------+-----------------------------------------
///   None            | anything      | None (no subs, nothing to shift)
///   Some(orig)      | None or Some(0)| Some(orig)        (pass-through, no seek)
///   Some(orig)      | Some(N>0)     | Some(shifted) if shift_srt succeeds,
///                   |               | else Some(orig) (graceful degradation —
///                   |               | subtitles will be desynced but playback
///                   |               | still works; a `tracing::warn` logs the
///                   |               | failure so the operator can investigate)
///
/// `hls_dir` is the destination directory for the shifted SRT file —
/// lives alongside the HLS segments so `do_cleanup` sweeps it on play end.
pub fn resolve_subtitle_path_for_seek(
    original: Option<&Path>,
    hls_dir: &Path,
    seek_to: Option<f64>,
) -> Option<PathBuf> {
    let orig = original?;
    // No seek, or zero seek → pass-through unchanged.
    let seek = match seek_to {
        Some(s) if s > 0.0 => s,
        _ => return Some(orig.to_path_buf()),
    };
    // No file on disk → pass-through (shift would fail anyway; let the
    // filter chain handle the missing-file case with its own error).
    if !orig.exists() {
        return Some(orig.to_path_buf());
    }
    let shifted = hls_dir.join("subtitle_shifted.srt");
    match shift_srt(orig, &shifted, seek) {
        Ok(0) => {
            // All subtitle entries are before the seek point — nothing to burn.
            // Return None so the transcode skips subtitle burn-in entirely.
            // Previously returned Some(empty file) → ffmpeg "Unable to open" error.
            tracing::info!(
                "Subtitle sync: shifted {} by {:.0}s, 0 entries retained — skipping subtitles for this segment",
                orig.display(),
                seek,
            );
            None
        }
        Ok(n) => {
            tracing::info!(
                "Subtitle sync: shifted {} by {:.0}s, {} entries retained → {}",
                orig.display(),
                seek,
                n,
                shifted.display()
            );
            Some(shifted)
        }
        Err(e) => {
            tracing::warn!(
                "Subtitle sync: shift_srt failed ({}), falling back to original — subtitles will be desynced by {:.0}s",
                e,
                seek
            );
            Some(orig.to_path_buf())
        }
    }
}

/// Detect audio/video codecs and duration of a media URL/file using ffprobe.
/// Codec detection result with preferred audio stream index.
pub struct CodecInfo {
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub duration: Option<f64>,
    /// Source video height in pixels (first video stream). Drives the
    /// browser-4K pass-through gate: a >1080 HEVC source to a browser target
    /// is stream-copied (full-res, no re-encode) rather than downscaled.
    pub height: Option<u32>,
    /// ffmpeg audio stream specifier for the preferred (English) audio track.
    /// e.g., "0:a:1" for the second audio stream. Falls back to "0:a:0" if
    /// no English track found. Used in -map and filter_complex references.
    pub audio_stream: String,
    /// The audio-only index (0-based among audio streams, for filter refs).
    pub audio_index: usize,
}

/// Match an mkv audio-track language tag (usually ISO 639-2, e.g. "dan")
/// against a wanted language (usually ISO 639-1 from TMDB, e.g. "da"), so a
/// Danish film's "da" original_language finds the "dan"-tagged audio track.
fn lang_tag_matches(track_lang: &str, want: &str) -> bool {
    let t = track_lang.to_ascii_lowercase();
    let w = want.to_ascii_lowercase();
    if t == w || t.starts_with(&w) || w.starts_with(&t) {
        return true;
    }
    matches!(
        (w.as_str(), t.as_str()),
        ("sv", "swe")
            | ("de", "ger")
            | ("fr", "fre")
            | ("nl", "dut")
            | ("ja", "jpn")
            | ("zh", "chi")
            | ("zh", "zho")
            | ("is", "isl")
            | ("es", "spa")
            | ("nb", "nor")
            | ("nn", "nor")
    )
}

/// Detect video/audio codecs, duration, and the preferred audio stream.
/// `preferred_lang` (ISO 639-1, from the title's TMDB `original_language`)
/// wins when present — so foreign films play in their ORIGINAL language, not
/// the English dub — then English, then Danish, then the first track.
/// What a media file actually is, read from the file rather than from its name.
///
/// 2026-09-06. The label under the episode title is built from this. Every
/// alternative was worse:
///
///   * The release NAME is a claim, and this project has two proofs it lies — a
///     release titled `...H.264-MeM` played as HEVC, and Local Bypass could serve
///     a 1.00 GB rip in place of the 5.09 GB release the ranker chose.
///   * VLC's `stats.demuxbitrate` is the INSTANTANEOUS demux rate. It moves with
///     buffering, says nothing about the encode, and its unit is undocumented in
///     the response. The number worth showing is the FILE bitrate: that is what
///     produces the compression artefacts, and what a gigabyte of mobile quota
///     buys.
///   * VLC's decoder report covers resolution and codec but exists only on the
///     VLC path. ffprobe works for every target, including Chromecast and the
///     browser.
///
/// Bitrate is size ÷ duration, TOTAL rather than video-only: MKV frequently
/// carries no per-stream `bit_rate` tag, and total is the figure that matches
/// both the file size and how release bitrates are normally quoted. It therefore
/// includes audio, which on a 5.1 EAC3 track is a few hundred kbps.
///
/// Safe on a still-downloading torrent: a sparse file reports its FULL logical
/// size, and the duration lives in the container header, so the answer is the
/// finished file's bitrate from the first moments of the download.
#[derive(Clone, Debug, serde::Serialize)]
pub struct MediaQuality {
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub duration_secs: f64,
    pub bitrate_bps: u64,
    /// Dolby Vision profile from the stream's DOVI configuration record, when the
    /// file carries one (2026-11-09). Read from the bytes because the NAME cannot
    /// tell: VisionQuest S01E03, S01E04 and S01E06 by the same group carry the
    /// identical `DV.HDR` label, and two are profile 8 while the third is profile 5.
    pub dv_profile: Option<u8>,
    /// `dv_bl_signal_compatibility_id`: what the base layer is without the Dolby
    /// metadata. 0 means nothing standard underneath (profile 5's shape); 1, 2 and
    /// 4 mean HDR10, SDR and HLG, which any player shows right.
    pub dv_bl_compat_id: Option<u8>,
}

impl MediaQuality {
    /// Dolby Vision with no ordinary picture underneath: profile 5, or any profile
    /// whose base-layer compatibility id is 0. VLC 3 cannot reshape it and shows
    /// green and purple. The name rule in `search::dolby_vision_without_fallback`
    /// is the cheap first pass; this is the verdict.
    pub fn dolby_vision_without_fallback(&self) -> bool {
        matches!(
            (self.dv_profile, self.dv_bl_compat_id),
            (Some(5), _) | (Some(_), Some(0))
        )
    }
}

/// How much of a file's beginning must be here before ffprobe is asked about it.
const PROBE_NEEDS_BYTES: u64 = 16 * 1024 * 1024;
/// How long one question about a file on disk may take. An answer comes in 0.1 s.
const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Is enough of the beginning here for ffprobe to answer from it?
///
/// With a video's header here and the rest still missing, ffprobe reads through every
/// missing byte for the next piece of video. On a 24 GB episode with its first 3 MB here
/// that took over three minutes, and the readiness poll that asked waited for it
/// (2026-12-29: ready to open long before, opened after 3 min 40 s). 8 MB was enough for
/// the same file. A file system that cannot say where the gaps are gets the time limit only.
pub fn opening_is_here(path: &std::path::Path) -> bool {
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else {
        return false;
    };
    crate::disk::contiguous_from(path, 0).is_none_or(|have| have >= len.min(PROBE_NEEDS_BYTES))
}

/// The least of a file's beginning that is worth asking about.
const PROBE_HEAD_MIN: u64 = 1024 * 1024;
/// The most that is handed over: streams, length and the Dolby Vision record stand first.
const PROBE_HEAD_MAX: u64 = 8 * 1024 * 1024;

/// What ffprobe is given of a file.
enum ProbeInput {
    /// The file itself: whole, or on a file system that cannot say where its gaps are.
    File,
    /// Only the beginning, as far as it has arrived. ffprobe then has no gap to read through,
    /// and answers in 0.1 s from the first megabyte of a file it could not open for minutes.
    Head(Vec<u8>),
}

/// None while less than `PROBE_HEAD_MIN` of the beginning is here.
fn probe_input(path: &std::path::Path) -> Option<ProbeInput> {
    use std::io::Read;
    let len = std::fs::metadata(path).ok()?.len();
    let Some(have) = crate::disk::contiguous_from(path, 0) else {
        return Some(ProbeInput::File);
    };
    if have >= len {
        return Some(ProbeInput::File);
    }
    if have < PROBE_HEAD_MIN {
        return None;
    }
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(have.min(PROBE_HEAD_MAX))
        .read_to_end(&mut head)
        .ok()?;
    Some(ProbeInput::Head(head))
}

/// Ask ffprobe `args` about a file that may still be downloading. An MP4 can keep its index
/// at the end, so its beginning alone says nothing: such a file is asked about itself once
/// `opening_is_here`.
async fn probe_file(path: &std::path::Path, args: &[&str]) -> Option<std::process::Output> {
    let answered = |out: &std::process::Output| {
        out.status.success() && out.stdout.iter().any(|b| b.is_ascii_digit())
    };
    if let ProbeInput::Head(head) = probe_input(path)? {
        let mut cmd = tokio::process::Command::new("ffprobe");
        cmd.args(args).arg("pipe:0");
        match run_probe(&mut cmd, Some(head), PROBE_LIMIT).await {
            Some(out) if answered(&out) => return Some(out),
            _ if !opening_is_here(path) => return None,
            _ => {}
        }
    }
    let mut cmd = tokio::process::Command::new("ffprobe");
    cmd.args(args).arg(path);
    run_probe(&mut cmd, None, PROBE_LIMIT).await
}

/// Run a probe, with `input` on its standard input; past `limit` it is killed and there is no
/// answer.
async fn run_probe(
    cmd: &mut tokio::process::Command,
    input: Option<Vec<u8>>,
    limit: std::time::Duration,
) -> Option<std::process::Output> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    cmd.kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take();
    let feed = async move {
        if let (Some(mut stdin), Some(bytes)) = (stdin, input) {
            // It stops reading once it knows enough, which closes the pipe on us.
            let _ = stdin.write_all(&bytes).await;
        }
    };
    let asked = async { tokio::join!(feed, child.wait_with_output()).1 };
    match tokio::time::timeout(limit, asked).await {
        Ok(out) => out.ok(),
        Err(_) => {
            tracing::warn!("a probe took over {}s and was stopped", limit.as_secs());
            None
        }
    }
}

/// A video file's length in seconds, or None while its beginning is not here yet.
pub async fn probe_duration(path: &std::path::Path) -> Option<f64> {
    let out = probe_file(
        path,
        &[
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ],
    )
    .await?;
    let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (secs > 0.0).then_some(secs)
}

/// Probe one file with ffprobe. ~100-300 ms, so callers cache by path — the
/// answer never changes for a given file. None while its beginning is not here yet.
pub async fn probe_media_quality(path: &std::path::Path) -> Option<MediaQuality> {
    let out = probe_file(
        path,
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            // `stream_side_data` carries the Dolby Vision configuration record; a
            // file without one simply has no `side_data_list`.
            "stream=codec_name,width,height:stream_side_data=dv_profile,dv_bl_signal_compatibility_id",
            "-show_entries",
            "format=duration,size",
            "-of",
            "json",
        ],
    )
    .await?;
    if !out.status.success() {
        return None;
    }
    let mut v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    // Asked about its beginning alone, ffprobe does not know the file's size.
    v["format"]["size"] = serde_json::json!(std::fs::metadata(path).ok()?.len().to_string());
    media_quality_from_ffprobe_json(&v)
}

/// The pure half of `probe_media_quality`, so the parse can be tested against
/// ffprobe output copied from real files.
pub fn media_quality_from_ffprobe_json(v: &serde_json::Value) -> Option<MediaQuality> {
    let st = v["streams"].as_array()?.first()?;
    let width = st["width"].as_u64().unwrap_or(0) as u32;
    let height = st["height"].as_u64().unwrap_or(0) as u32;
    let codec = st["codec_name"].as_str().unwrap_or("").to_string();
    let duration: f64 = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    // ffprobe's `format.size` is the file's own size, which for a sparse torrent
    // file is the LOGICAL size — exactly what is wanted, since the label should
    // describe the finished encode rather than how much has arrived so far.
    let size: u64 = v["format"]["size"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if width == 0 || duration <= 0.0 {
        return None;
    }
    let bitrate_bps = if size > 0 {
        ((size as f64 * 8.0) / duration) as u64
    } else {
        0
    };
    let dovi = st["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find(|d| d.get("dv_profile").is_some()));
    let dv_field = |k: &str| dovi.and_then(|d| d[k].as_u64()).map(|n| n.min(255) as u8);
    Some(MediaQuality {
        width,
        height,
        codec,
        duration_secs: duration,
        bitrate_bps,
        dv_profile: dv_field("dv_profile"),
        dv_bl_compat_id: dv_field("dv_bl_signal_compatibility_id"),
    })
}

#[cfg(test)]
mod dolby_vision_probe_tests {
    use super::*;

    // Both blobs are ffprobe's own output for files in the media dir on 2026-11-09:
    // VisionQuest S01E06 and S01E03 by MeM.GP, named identically `DV.HDR`.
    const PROFILE_5: &str = r#"{"programs":[],"streams":[{"codec_name":"hevc","width":3840,"height":2160,
        "side_data_list":[{"dv_profile":5,"dv_bl_signal_compatibility_id":0}]}],
        "format":{"duration":"3248.256000","size":"6953664423"}}"#;
    const PROFILE_8: &str = r#"{"programs":[],"streams":[{"codec_name":"hevc","width":3840,"height":2160,
        "side_data_list":[{"dv_profile":8,"dv_bl_signal_compatibility_id":1}]}],
        "format":{"duration":"3119.104000","size":"4649254842"}}"#;
    const NO_DV: &str = r#"{"programs":[],"streams":[{"codec_name":"h264","width":1920,"height":1080}],
        "format":{"duration":"3119.104000","size":"2449254842"}}"#;

    fn parse(s: &str) -> MediaQuality {
        media_quality_from_ffprobe_json(&serde_json::from_str(s).unwrap()).unwrap()
    }

    #[test]
    fn profile_5_is_read_from_the_bytes_whatever_the_name_said() {
        let q = parse(PROFILE_5);
        assert_eq!((q.dv_profile, q.dv_bl_compat_id), (Some(5), Some(0)));
        assert!(q.dolby_vision_without_fallback());
        assert_eq!(q.width, 3840);
        assert_eq!(q.codec, "hevc");
    }

    #[test]
    fn profile_8_with_an_hdr10_base_plays_right() {
        let q = parse(PROFILE_8);
        assert_eq!((q.dv_profile, q.dv_bl_compat_id), (Some(8), Some(1)));
        assert!(!q.dolby_vision_without_fallback());
    }

    #[test]
    fn a_file_without_dolby_vision_has_no_record_and_is_not_flagged() {
        let q = parse(NO_DV);
        assert_eq!((q.dv_profile, q.dv_bl_compat_id), (None, None));
        assert!(!q.dolby_vision_without_fallback());
    }
}

pub async fn detect_codecs(url: &str, preferred_lang: Option<&str>) -> Result<CodecInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,index,width,height",
            "-show_entries",
            "stream_tags=language",
            "-show_entries",
            "format=duration",
            url,
        ])
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}{}", stdout, stderr);

    let mut video_codec = None;
    let mut audio_codec = None;
    let mut duration = None;
    let mut height: Option<u32> = None;
    // Per-stream buffers, finalized at [/STREAM] so parsing is INDEPENDENT of the
    // order ffprobe emits fields. ffprobe emits codec_name BEFORE codec_type, which
    // silently left video_codec/audio_codec unset in the old classify-at-codec_name
    // approach → the 4K pass-through gate's HEVC check failed → every 4K play fell
    // into the NVENC transcode that chokes on the source. (2026-07-13)
    let mut cur_codec: Option<String> = None;
    let mut cur_type: Option<String> = None;
    let mut cur_lang: Option<String> = None;
    let mut cur_height: Option<u32> = None;

    // Collect all audio streams with their language tags
    struct AudioStream {
        audio_index: usize,
        codec: String,
        lang: String,
    }
    let mut audio_streams: Vec<AudioStream> = Vec::new();
    let mut audio_count = 0usize;

    for raw in combined.lines() {
        let line = raw.trim();
        if line == "[STREAM]" {
            cur_codec = None;
            cur_type = None;
            cur_lang = None;
            cur_height = None;
        } else if let Some(cn) = line.strip_prefix("codec_name=") {
            cur_codec = Some(cn.trim().to_string());
        } else if let Some(ct) = line.strip_prefix("codec_type=") {
            cur_type = Some(ct.trim().to_string());
        } else if let Some(h) = line.strip_prefix("height=") {
            if let Ok(v) = h.trim().parse::<u32>() {
                if v > 0 {
                    cur_height = Some(v);
                }
            }
        } else if let Some(lang) = line.strip_prefix("TAG:language=") {
            cur_lang = Some(lang.trim().to_lowercase());
        } else if line == "[/STREAM]" {
            // Finalize this stream — order-independent (all fields now buffered).
            match cur_type.as_deref() {
                Some("video") => {
                    if video_codec.is_none() {
                        video_codec = cur_codec.clone();
                    }
                    // First video stream's height (guard against attached-pic /
                    // thumbnail streams overwriting a real value).
                    if height.is_none() {
                        height = cur_height;
                    }
                }
                Some("audio") => {
                    let codec = cur_codec.clone().unwrap_or_default();
                    if audio_codec.is_none() {
                        audio_codec = Some(codec.clone());
                    }
                    audio_streams.push(AudioStream {
                        audio_index: audio_count,
                        codec,
                        lang: cur_lang.clone().unwrap_or_default(),
                    });
                    audio_count += 1;
                }
                _ => {}
            }
            cur_codec = None;
            cur_type = None;
            cur_lang = None;
            cur_height = None;
        } else if let Some(dur) = line.strip_prefix("duration=") {
            // In the trailing [FORMAT] block (not inside a stream).
            if let Ok(d) = dur.trim().parse::<f64>() {
                duration = Some(d);
            }
        }
    }

    // Pick preferred audio. The title's ORIGINAL language wins — foreign films
    // play in their original language, never a dub (Ghibli in Japanese,
    // Parasite in Korean, The Last Viking in Danish). For a foreign original
    // whose exact tag isn't found, we STILL avoid the English dub by preferring
    // ANY non-English track before falling back to English. Then Danish (Nordic
    // originals like Riders of Justice ship an Italian dub first, Danish at
    // a:1), else the first track.
    let foreign = preferred_lang
        .map(|l| !(l.eq_ignore_ascii_case("en") || l.eq_ignore_ascii_case("eng")))
        .unwrap_or(false);
    let preferred = preferred_lang
        .and_then(|want| {
            audio_streams
                .iter()
                .find(|a| lang_tag_matches(&a.lang, want))
        })
        .or_else(|| {
            // Foreign original, exact tag missing → any non-English track beats
            // the English dub.
            if foreign {
                audio_streams
                    .iter()
                    .find(|a| a.lang != "eng" && a.lang != "en")
            } else {
                None
            }
        })
        .or_else(|| {
            audio_streams
                .iter()
                .find(|a| a.lang == "eng" || a.lang == "en")
        })
        .or_else(|| {
            audio_streams
                .iter()
                .find(|a| a.lang == "dan" || a.lang == "da")
        })
        .or_else(|| audio_streams.first());

    let (audio_index, preferred_codec) = match preferred {
        Some(a) => {
            tracing::info!(
                "Preferred audio: stream a:{} lang={} codec={}",
                a.audio_index,
                a.lang,
                a.codec
            );
            (a.audio_index, Some(a.codec.clone()))
        }
        None => (0, audio_codec.clone()),
    };

    Ok(CodecInfo {
        video_codec,
        audio_codec: preferred_codec.or(audio_codec),
        duration,
        height,
        audio_stream: format!("0:a:{}", audio_index),
        audio_index,
    })
}

/// Returns true if the audio codec needs transcoding for Chromecast.
pub fn audio_needs_transcode(codec: &str) -> bool {
    matches!(codec, "ac3" | "eac3" | "dts" | "truehd" | "dca")
}

/// Returns true if the video codec needs transcoding for Chromecast.
/// Basic Chromecasts only support H.264. HEVC/VP9/AV1 need re-encoding.
pub fn video_needs_transcode(codec: &str) -> bool {
    matches!(codec, "hevc" | "h265" | "vp9" | "av1")
}

/// Resolve intro clip path from config directory.
pub fn find_intro() -> Option<PathBuf> {
    let config_dir = dirs::config_dir()?.join("spela").join("intro.mp4");
    if config_dir.exists() {
        Some(config_dir)
    } else {
        None
    }
}

/// A file path as ffmpeg's filter arguments want it: `:` separates options and
/// `\` escapes, so a Windows path goes in with forward slashes.
fn ffmpeg_filter_path(path: &str, windows: bool) -> String {
    let path = if windows {
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    path.replace(':', "\\:")
}

/// Build the no-intro HLS video filter for NVENC re-encode paths.
///
/// May 12, 2026: normalize ALL HLS NVENC output to 30 fps so the
/// hard-coded High@4.0 Chromecast contract stays valid even for 1080p50
/// / HFR sources. Without the fps clamp, subtitle-burn or HEVC-reencode
/// paths can feed 50 fps frames into `h264_nvenc -level:v 4.0`, and
/// NVENC aborts before writing the first segment:
/// `InitializeEncoder failed: invalid param (8): Invalid Level`.
///
/// This is deliberately conservative. Chromecast playback values a stable
/// HLS startup over preserving HFR output, and 30 fps keeps the synthetic
/// `/hls/master.m3u8` CODECS string (`avc1.640028`) truthful.
fn build_hls_nvenc_video_filter(subtitle_path: Option<&Path>) -> String {
    match subtitle_path {
        Some(path) => {
            let srt_str = ffmpeg_filter_path(&path.to_string_lossy(), cfg!(windows));
            format!("subtitles='{}',fps=30,format=yuv420p", srt_str)
        }
        None => "fps=30,format=yuv420p".to_string(),
    }
}

/// Append the fixed-GOP arguments that keep HLS segment boundaries aligned
/// to the 6-second muxer clock on Chromecast.
///
/// Apr 30, 2026 introduced this for the intro concat path after CrKey 1.56
/// stalled once segment boundaries drifted away from keyframes. May 12,
/// 2026 extends the same policy to the plain no-intro HLS re-encode paths:
/// subtitle burn-in and codec-conversion streams were still leaving GOP
/// cadence up to NVENC, which produced ~8.33s segments on episode-4 tests
/// and left the receiver looping on `seg_00000.ts`.
fn append_hls_fixed_gop_args(args: &mut Vec<String>) {
    args.extend([
        "-g".into(),
        "180".into(),
        "-keyint_min".into(),
        "180".into(),
        "-sc_threshold".into(),
        "0".into(),
        "-force_key_frames".into(),
        "expr:gte(t,n_forced*6)".into(),
    ]);
}

/// Transcode media from an HTTP URL (progressive/streaming input) into a
/// chunked-transfer fragmented MP4 served by `/stream/transcode`.
///
/// **Deprecated for new chromecast plays as of Apr 15, 2026** — the
/// chunked-transfer fMP4 path is rejected by Chromecast Default Media
/// Receiver (see `transcode_hls` doc comment for the full diagnosis). New
/// plays go through `transcode_hls`. This function is kept for the Custom
/// Cast Receiver flow (which uses Shaka Player and a different stream URL
/// path) and as a fallback for non-chromecast targets that can handle
/// chunked-transfer fMP4.
#[allow(dead_code)]
pub async fn transcode(
    input_url: &str,
    media_dir: &Path,
    subtitle_path: Option<&Path>,
    intro_path: Option<&Path>,
    video_reencode: bool,
    seek_to: Option<f64>,
    audio_index: usize,
) -> Result<(PathBuf, u32)> {
    let output_path = media_dir.join("transcoded_aac.mp4");
    let has_intro = intro_path.is_some();
    let has_subs = subtitle_path.is_some_and(|p| p.exists());

    let mut args: Vec<String> = Vec::new();

    // Input 0: intro clip (if present, no -re — plays at full speed)
    if let Some(intro) = intro_path {
        args.extend(["-i".into(), intro.to_string_lossy().to_string()]);
    }

    // Input 1 (or 0 if no intro): main stream
    if let Some(seek) = seek_to {
        if seek > 0.0 {
            args.extend(["-ss".into(), seek.to_string()]);
        }
    }
    // Reconnect flags are HTTP-only — they cause FFmpeg to error on file:// URLs
    let is_local_file = input_url.starts_with("file://") || input_url.starts_with("/");
    if !is_local_file {
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_at_eof".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_delay_max".into(),
            "30".into(),
            "-rw_timeout".into(),
            "60000000".into(),
        ]);
    }
    // Strip file:// prefix for FFmpeg (it expects bare paths for local files)
    let ffmpeg_input = if let Some(path) = input_url.strip_prefix("file://") {
        path.to_string()
    } else {
        input_url.to_string()
    };
    args.extend(["-i".into(), ffmpeg_input]);

    // Build filter chain based on what's needed
    let main_idx = if has_intro { 1 } else { 0 };

    if has_intro {
        // Concat requires re-encoding both streams via NVENC.
        // Scale both to 1080p for safe concat (intro is already 1080p,
        // but main stream might vary). Apply subtitles to main if needed.
        let mut filter = String::new();

        // Apr 28, 2026: ALL video paths through h264_nvenc must end with
        // format=yuv420p. NVENC's h264 encoder rejects 10-bit input
        // (yuv420p10le, common for HEVC Main 10 sources like ELiTE/MeGusta
        // releases): "10 bit encode not supported / No capable devices
        // found / Nothing was written into output file" → 0 segments → cast
        // IDLE at <init>. Forcing yuv420p as the last filter step
        // downconverts to 8-bit before NVENC sees the frames. No-op for
        // already-8-bit inputs.

        // Intro: scale + ensure compatible format
        filter.push_str("[0:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v0]; ");
        filter.push_str("[0:a:0]aresample=48000[a0]; "); // Intro always has one audio track

        // Main stream: scale + optional subtitles
        if has_subs {
            let srt_str =
                ffmpeg_filter_path(&subtitle_path.unwrap().to_string_lossy(), cfg!(windows));
            filter.push_str(&format!(
                "[{}:v]subtitles='{}',scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                main_idx, srt_str
            ));
        } else {
            filter.push_str(&format!(
                "[{}:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                main_idx
            ));
        }
        filter.push_str(&format!(
            "[{}:a:{}]aresample=48000[a1]; ",
            main_idx, audio_index
        ));

        // Concat
        filter.push_str("[v0][a0][v1][a1]concat=n=2:v=1:a=1[v][a]");

        args.extend([
            "-filter_complex".into(),
            filter,
            "-map".into(),
            "[v]".into(),
            "-map".into(),
            "[a]".into(),
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p4".into(),
            "-cq".into(),
            "23".into(),
            // Apr 30, 2026 — intro-concat fix (Apr 18 hypothesis, Apr 19 proposal).
            // The intro→main seam is a hard scene change; NVENC's default
            // scene-detection inserts an unscheduled IDR there, desyncing GOP
            // cadence from the HLS segmenter's 6s clock. By segment 5 the
            // accumulated drift causes either (a) a non-keyframe segment start,
            // or (b) EXTINF-vs-actual-duration mismatch beyond Shaka's tolerance
            // → CrKey 1.56 buffers indefinitely. Belt-and-suspenders fix:
            //   -g 180 -keyint_min 180 — fixed 6s GOP at the 30fps the filter pipes
            //   -sc_threshold 0          — disable scene-change IDR injection (x264-flavored,
            //                              NVENC may ignore but harmless)
            //   -force_key_frames expr:gte(t,n_forced*6) — guarantees an IDR at every
            //                              6s boundary regardless of encoder cadence;
            //                              this alone would suffice but the others
            //                              constrain encoder choice for predictability.
            "-g".into(),
            "180".into(),
            "-keyint_min".into(),
            "180".into(),
            "-sc_threshold".into(),
            "0".into(),
            "-force_key_frames".into(),
            "expr:gte(t,n_forced*6)".into(),
        ]);
    } else {
        // No intro: explicitly map video + preferred audio track.
        // Without -map, ffmpeg picks the DEFAULT audio (could be Russian).
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            format!("0:a:{}", audio_index),
        ]);

        if has_subs {
            let srt_str =
                ffmpeg_filter_path(&subtitle_path.unwrap().to_string_lossy(), cfg!(windows));
            args.extend([
                // format=yuv420p forces 8-bit before NVENC — see comment above.
                "-vf".into(),
                format!("subtitles='{}',format=yuv420p", srt_str),
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-cq".into(),
                "23".into(),
            ]);
        } else if video_reencode {
            args.extend([
                // format=yuv420p forces 8-bit before NVENC — see comment above.
                "-vf".into(),
                "format=yuv420p".into(),
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-cq".into(),
                "23".into(),
            ]);
        } else {
            args.extend(["-c:v".into(), "copy".into()]);
        }
    }

    args.extend([
        "-c:a".into(),
        "aac".into(),
        "-ac".into(),
        "2".into(),
        "-b:a".into(),
        "192k".into(),
        "-dn".into(), // Strip data streams (bin_data) — Chromecast rejects them
        "-map_metadata".into(),
        "-1".into(), // Strip metadata tracks
        "-movflags".into(),
        "frag_keyframe+empty_moov+default_base_moof".into(),
        "-y".into(),
        output_path.to_str().unwrap_or("transcoded_aac.mp4").into(),
    ]);

    tracing::info!("ffmpeg args: {:?}", args);

    // Log FFmpeg stderr to a file for debugging (was /dev/null — invisible failures).
    // Apr 29, 2026: rotate before truncating so the LAST stream's log
    // survives the next stream's File::create. Without this, debugging an
    // intermittent failure that recurs the next play is impossible — the
    // first stream's log gets overwritten when the second stream starts.
    // (Apr 28 incident: lost the H.264 5-min freeze evidence by switching
    // to HEVC mid-investigation.)
    let ffmpeg_log_path = media_dir
        .parent()
        .and_then(|_| dirs::home_dir())
        .map(|h| h.join(".spela").join("ffmpeg.log"))
        .unwrap_or_else(|| media_dir.join("ffmpeg.log"));
    rotate_ffmpeg_log(&ffmpeg_log_path);
    let stderr_file = std::fs::File::create(&ffmpeg_log_path).unwrap_or_else(|_| {
        std::fs::File::create("/tmp/spela-ffmpeg.log").expect("Cannot create any log file")
    });
    tracing::info!("FFmpeg stderr → {:?}", ffmpeg_log_path);

    let args = adapt_h264_encoder_args(args, h264_encoder());
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()?;

    let pid = child.id().unwrap_or(0);

    // Spawn a background task to reap the child when it exits.
    // Without this, killed ffmpeg processes become zombies because
    // nobody calls waitpid() on them. The task just awaits completion
    // and discards the result — we track liveness by PID elsewhere.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });

    Ok((output_path, pid))
}

/// Transcode media to HLS (HTTP Live Streaming) instead of fragmented MP4.
///
/// **Why this exists** (Apr 15, 2026): Chromecast Default Media Receiver
/// rejects spela's chunked-transfer fMP4 endpoint — the player engine loads
/// the LOAD message, the receiver acknowledges it, but `player_state` stays
/// IDLE and the TV shows the blue cast icon ("blue cast icon" failure mode).
/// Confirmed against [Igalia/cog#463](https://github.com/Igalia/cog/issues/463):
/// "media framework requires either a known content length or complete data
/// delivery, not incremental chunked delivery." HLS is the format the
/// receiver is built around (Shaka Player handles it natively), and the same
/// content served as an HLS manifest + segments plays without any of the
/// fMP4 chunked-transfer issues.
///
/// Output layout under `<media_dir>/transcoded_hls/`:
///   - `playlist.m3u8` — the HLS manifest (event-type, appendable, finalized
///     with ENDLIST when ffmpeg closes)
///   - `init.mp4`      — the fmp4 init segment (moov box)
///   - `seg_00001.m4s`, `seg_00002.m4s`, ... — 6-second fmp4 segments
///
/// Returns `(playlist_path, ffmpeg_pid)`. Caller is expected to:
///   1. Wait for `playlist.m3u8` + `init.mp4` + at least one `seg_*.m4s` to
///      exist before sending the cast LOAD message.
///   2. Cast the URL `http://<stream_host>:<port>/hls/playlist.m3u8` with
///      content-type `application/vnd.apple.mpegurl`.
///   3. On stop, kill the ffmpeg PID and delete `<media_dir>/transcoded_hls/`
///      recursively (handled by `do_cleanup` in server.rs).
///
/// Mirrors the filter chain of `transcode()` for intro concat + subtitle
/// burn-in + NVENC video re-encode + AAC audio. The only difference from
/// `transcode()` is the muxer: `-f hls -hls_segment_type fmp4 ...` instead
/// of `-movflags frag_keyframe+empty_moov+default_base_moof`.
pub struct HlsTranscodeInfo {
    pub manifest_path: PathBuf,
    pub ffmpeg_pid: u32,
    pub adaptive: bool,
    pub primary_segment_prefix: String,
    /// fMP4/CMAF segments (`.m4s` + `init.mp4`) rather than mpegts (`.ts`).
    /// True only for the browser 4K pass-through path (HEVC requires fMP4).
    pub fmp4: bool,
}

pub async fn transcode_hls(
    input_url: &str,
    media_dir: &Path,
    subtitle_path: Option<&Path>,
    intro_path: Option<&Path>,
    video_reencode: bool,
    seek_to: Option<f64>,
    audio_index: usize,
    adaptive: bool,
) -> Result<HlsTranscodeInfo> {
    let hls_dir = media_dir.join("transcoded_hls");
    let _ = std::fs::remove_dir_all(&hls_dir);
    std::fs::create_dir_all(&hls_dir)?;

    let effective_subtitle_path = resolve_subtitle_path_for_seek(subtitle_path, &hls_dir, seek_to);
    let subtitle_path = effective_subtitle_path.as_deref();
    let has_intro = intro_path.is_some();
    let has_subs = subtitle_path.is_some_and(|p| p.exists());
    let main_idx = if has_intro { 1 } else { 0 };

    let mut args: Vec<String> = Vec::new();
    if let Some(intro) = intro_path {
        args.extend(["-i".into(), intro.to_string_lossy().to_string()]);
    }
    if let Some(seek) = seek_to {
        if seek > 0.0 {
            args.extend(["-ss".into(), seek.to_string()]);
        }
    }
    let is_local_file = input_url.starts_with("file://") || input_url.starts_with("/");
    if !is_local_file {
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_at_eof".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_delay_max".into(),
            "30".into(),
            "-rw_timeout".into(),
            "60000000".into(),
        ]);
    }
    let ffmpeg_input = if let Some(path) = input_url.strip_prefix("file://") {
        path.to_string()
    } else {
        input_url.to_string()
    };
    args.extend(["-i".into(), ffmpeg_input]);

    let manifest_path = if adaptive {
        hls_dir.join("stream_0.m3u8")
    } else {
        hls_dir.join("playlist.m3u8")
    };

    if adaptive {
        let mut filter = String::new();
        if has_intro {
            filter.push_str("[0:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v0]; ");
            filter.push_str("[0:a:0]aresample=48000[a0]; ");
            if has_subs {
                let srt_str =
                    ffmpeg_filter_path(&subtitle_path.unwrap().to_string_lossy(), cfg!(windows));
                filter.push_str(&format!(
                    "[{}:v]subtitles='{}',scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                    main_idx, srt_str
                ));
            } else {
                filter.push_str(&format!(
                    "[{}:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                    main_idx
                ));
            }
            filter.push_str(&format!(
                "[{}:a:{}]aresample=48000[a1]; ",
                main_idx, audio_index
            ));
            filter.push_str("[v0][a0][v1][a1]concat=n=2:v=1:a=1[vcat][acat]; ");
            filter.push_str("[vcat]split=2[vhi_src][vlo_src]; ");
            filter.push_str("[vhi_src]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1[vhi]; ");
            filter.push_str("[vlo_src]scale=854:480:force_original_aspect_ratio=decrease,pad=854:480:(ow-iw)/2:(oh-ih)/2,setsar=1[vlo]; ");
            filter.push_str("[acat]asplit=2[ahi][alo]");
        } else {
            let video_filter = build_hls_nvenc_video_filter(subtitle_path);
            filter.push_str(&format!(
                "[0:v]{},split=2[vhi_src][vlo_src]; ",
                video_filter
            ));
            filter.push_str("[vhi_src]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1[vhi]; ");
            filter.push_str("[vlo_src]scale=854:480:force_original_aspect_ratio=decrease,pad=854:480:(ow-iw)/2:(oh-ih)/2,setsar=1[vlo]; ");
            filter.push_str(&format!(
                "[0:a:{}]aresample=48000,asplit=2[ahi][alo]",
                audio_index
            ));
        }

        args.extend([
            "-filter_complex".into(),
            filter,
            "-map".into(),
            "[vhi]".into(),
            "-map".into(),
            "[ahi]".into(),
            "-map".into(),
            "[vlo]".into(),
            "-map".into(),
            "[alo]".into(),
            "-c:v:0".into(),
            "h264_nvenc".into(),
            "-preset:v:0".into(),
            "p4".into(),
            "-profile:v:0".into(),
            "high".into(),
            "-level:v:0".into(),
            "4.0".into(),
            "-b:v:0".into(),
            "5000k".into(),
            "-maxrate:v:0".into(),
            "6000k".into(),
            "-bufsize:v:0".into(),
            "10000k".into(),
            "-c:v:1".into(),
            "h264_nvenc".into(),
            "-preset:v:1".into(),
            "p4".into(),
            "-profile:v:1".into(),
            "high".into(),
            "-level:v:1".into(),
            "3.1".into(),
            "-b:v:1".into(),
            "1200k".into(),
            "-maxrate:v:1".into(),
            "1500k".into(),
            "-bufsize:v:1".into(),
            "3000k".into(),
        ]);
        append_hls_fixed_gop_args(&mut args);
        args.extend([
            "-c:a:0".into(),
            "aac".into(),
            "-ac:a:0".into(),
            "2".into(),
            "-b:a:0".into(),
            "128k".into(),
            "-c:a:1".into(),
            "aac".into(),
            "-ac:a:1".into(),
            "2".into(),
            "-b:a:1".into(),
            "96k".into(),
            "-dn".into(),
            "-map_metadata".into(),
            "-1".into(),
            "-f".into(),
            "hls".into(),
            "-hls_time".into(),
            "6".into(),
            "-hls_list_size".into(),
            "0".into(),
            "-hls_segment_type".into(),
            "mpegts".into(),
            "-hls_segment_filename".into(),
            hls_dir.join("seg_%v_%05d.ts").to_string_lossy().to_string(),
            "-hls_flags".into(),
            "temp_file".into(),
            "-master_pl_name".into(),
            "master.m3u8".into(),
            "-var_stream_map".into(),
            "v:0,a:0 v:1,a:1".into(),
            "-y".into(),
            hls_dir.join("stream_%v.m3u8").to_string_lossy().to_string(),
        ]);
    } else if has_intro {
        let mut filter = String::new();
        filter.push_str("[0:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v0]; ");
        filter.push_str("[0:a:0]aresample=48000[a0]; ");
        if has_subs {
            let srt_str =
                ffmpeg_filter_path(&subtitle_path.unwrap().to_string_lossy(), cfg!(windows));
            filter.push_str(&format!(
                "[{}:v]subtitles='{}',scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                main_idx, srt_str
            ));
        } else {
            filter.push_str(&format!(
                "[{}:v]scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,format=yuv420p[v1]; ",
                main_idx
            ));
        }
        filter.push_str(&format!(
            "[{}:a:{}]aresample=48000[a1]; ",
            main_idx, audio_index
        ));
        filter.push_str("[v0][a0][v1][a1]concat=n=2:v=1:a=1[v][a]");
        args.extend([
            "-filter_complex".into(),
            filter,
            "-map".into(),
            "[v]".into(),
            "-map".into(),
            "[a]".into(),
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p4".into(),
            "-cq".into(),
            "23".into(),
            "-profile:v".into(),
            "high".into(),
            "-level:v".into(),
            "4.0".into(),
        ]);
        append_hls_fixed_gop_args(&mut args);
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-ac".into(),
            "2".into(),
            "-b:a".into(),
            "192k".into(),
        ]);
    } else {
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            format!("0:a:{}", audio_index),
        ]);
        if has_subs {
            args.extend([
                "-vf".into(),
                build_hls_nvenc_video_filter(subtitle_path),
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-cq".into(),
                "23".into(),
                "-profile:v".into(),
                "high".into(),
                "-level:v".into(),
                "4.0".into(),
            ]);
            append_hls_fixed_gop_args(&mut args);
        } else if video_reencode {
            args.extend([
                "-vf".into(),
                build_hls_nvenc_video_filter(None),
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-cq".into(),
                "23".into(),
                "-profile:v".into(),
                "high".into(),
                "-level:v".into(),
                "4.0".into(),
            ]);
            append_hls_fixed_gop_args(&mut args);
        } else {
            args.extend(["-c:v".into(), "copy".into()]);
        }
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-ac".into(),
            "2".into(),
            "-b:a".into(),
            "192k".into(),
        ]);
    }

    if !adaptive {
        args.extend([
            "-dn".into(),
            "-map_metadata".into(),
            "-1".into(),
            "-f".into(),
            "hls".into(),
            "-hls_time".into(),
            "6".into(),
            "-hls_list_size".into(),
            "0".into(),
            "-hls_segment_type".into(),
            "mpegts".into(),
            "-hls_segment_filename".into(),
            hls_dir.join("seg_%05d.ts").to_string_lossy().to_string(),
            "-hls_flags".into(),
            "temp_file".into(),
            "-y".into(),
            manifest_path.to_string_lossy().to_string(),
        ]);
    }

    tracing::info!("ffmpeg HLS args: {:?}", args);

    let ffmpeg_log_path = media_dir
        .parent()
        .and_then(|_| dirs::home_dir())
        .map(|h| h.join(".spela").join("ffmpeg.log"))
        .unwrap_or_else(|| media_dir.join("ffmpeg.log"));
    rotate_ffmpeg_log(&ffmpeg_log_path);
    let stderr_file = std::fs::File::create(&ffmpeg_log_path).unwrap_or_else(|_| {
        std::fs::File::create("/tmp/spela-ffmpeg.log").expect("Cannot create any log file")
    });
    tracing::info!("FFmpeg HLS stderr → {:?}", ffmpeg_log_path);

    let args = adapt_h264_encoder_args(args, h264_encoder());
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()?;

    let pid = child.id().unwrap_or(0);
    tokio::spawn(async move {
        let _ = child.wait().await;
    });

    Ok(HlsTranscodeInfo {
        manifest_path,
        ffmpeg_pid: pid,
        adaptive,
        primary_segment_prefix: if adaptive {
            "seg_0_".into()
        } else {
            "seg_".into()
        },
        fmp4: false,
    })
}

/// Browser 4K pass-through (2026-07-13): stream-COPY the source video into an
/// fMP4/CMAF HLS output — no re-encode, no downscale — so a >1080p HEVC source
/// plays at its full native resolution + bitrate in a HEVC-capable browser
/// (Chrome/Safari on Apple silicon decode `hvc1` via MSE). Only the audio is
/// transcoded to AAC stereo (E-AC3/DTS aren't browser-playable) — cheap, no GPU.
/// fMP4 is MANDATORY for HEVC-in-HLS (mpegts can't carry it to a browser), and
/// `-master_pl_name` makes ffmpeg write a master.m3u8 whose CODECS is DERIVED
/// from the copied stream (`hvc1…`), so hls.js requests the correct MSE type —
/// unlike the synthetic single-variant master, which hardcodes `avc1`.
/// `PLAYLIST-TYPE:EVENT` → the player starts at 0 and grows (no live-edge stall,
/// no VOD-padding needed). NOT for the Chromecast path (CrKey 1.56 can't do
/// HEVC/4K). The `.m4s`/`init.mp4` fMP4 layout also signals the playlist handler
/// to skip VOD-padding (which is `.ts`-only).
pub async fn transcode_hls_passthrough(
    input_url: &str,
    media_dir: &Path,
    audio_index: usize,
) -> Result<HlsTranscodeInfo> {
    let hls_dir = media_dir.join("transcoded_hls");
    let _ = std::fs::remove_dir_all(&hls_dir);
    std::fs::create_dir_all(&hls_dir)?;

    let mut args: Vec<String> = Vec::new();
    let is_local_file = input_url.starts_with("file://") || input_url.starts_with("/");
    if !is_local_file {
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_at_eof".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_delay_max".into(),
            "30".into(),
            "-rw_timeout".into(),
            "60000000".into(),
        ]);
    }
    let ffmpeg_input = input_url
        .strip_prefix("file://")
        .map(|p| p.to_string())
        .unwrap_or_else(|| input_url.to_string());
    args.extend(["-i".into(), ffmpeg_input]);

    let manifest_path = hls_dir.join("playlist.m3u8");
    args.extend([
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        format!("0:a:{}", audio_index),
        "-c:v".into(),
        "copy".into(),
        // Force hvc1 sample-entry (not hev1) so Safari + Chrome MSE accept it.
        "-tag:v".into(),
        "hvc1".into(),
        "-c:a".into(),
        "aac".into(),
        "-ac".into(),
        "2".into(),
        "-b:a".into(),
        "192k".into(),
        "-dn".into(),
        "-map_metadata".into(),
        "-1".into(),
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        "6".into(),
        "-hls_list_size".into(),
        "0".into(),
        // NO -hls_playlist_type (bare live) — the established spela pattern from
        // commit 18534f68: ffmpeg writes #EXT-X-ENDLIST automatically on exit, so
        // the manifest is "live/growing" during the copy and becomes VOD when the
        // transcode finishes. hls.js decides live-vs-VOD by ENDLIST presence, so
        // on completion it stops live-syncing the playhead toward the far edge —
        // that live-sync was the "frames jump to random segments far into the
        // source" bug. My earlier `event` NEVER wrote ENDLIST → eternally live →
        // jump; and both `event`/`vod` PLAYLIST-TYPE tags are HLS-v6 features that
        // 18534f68 deliberately dropped. During the pre-ENDLIST copy window,
        // startPosition:0 (SPA hls.js) holds the playhead at 0. (2026-07-13)
        "-hls_segment_type".into(),
        "fmp4".into(),
        "-hls_fmp4_init_filename".into(),
        "init.mp4".into(),
        "-hls_segment_filename".into(),
        hls_dir.join("seg_%05d.m4s").to_string_lossy().to_string(),
        "-master_pl_name".into(),
        "master.m3u8".into(),
        "-hls_flags".into(),
        "temp_file".into(),
        "-y".into(),
        manifest_path.to_string_lossy().to_string(),
    ]);

    tracing::info!("ffmpeg 4K pass-through (video copy) args: {:?}", args);
    let ffmpeg_log_path = dirs::home_dir()
        .map(|h| h.join(".spela").join("ffmpeg.log"))
        .unwrap_or_else(|| media_dir.join("ffmpeg.log"));
    rotate_ffmpeg_log(&ffmpeg_log_path);
    let stderr_file = std::fs::File::create(&ffmpeg_log_path)
        .unwrap_or_else(|_| std::fs::File::create("/tmp/spela-ffmpeg.log").expect("log file"));
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()?;
    let pid = child.id().unwrap_or(0);
    tokio::spawn(async move {
        let _ = child.wait().await;
    });

    Ok(HlsTranscodeInfo {
        manifest_path,
        ffmpeg_pid: pid,
        adaptive: false,
        primary_segment_prefix: "seg_".into(),
        fmp4: true,
    })
}

#[cfg(test)]
mod encoder_tests {
    use super::*;

    // Copied from `ffmpeg -hide_banner -encoders` on the Mac Mini (Homebrew
    // ffmpeg, 2026-11-03): VideoToolbox and libx264, no NVENC.
    const MAC_LISTING: &str = " V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)\n V....D libx264rgb           libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 RGB (codec h264)\n V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)\n V....D libx265              libx265 H.265 / HEVC (codec hevc)\n";

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn mac_listing_picks_videotoolbox() {
        assert_eq!(pick_h264_encoder(MAC_LISTING), H264Encoder::VideoToolbox);
    }

    #[test]
    fn nvenc_wins_when_listed() {
        // The server's listing was not reachable when this was written; only the
        // name column matters, and FFmpeg names the encoder `h264_nvenc`.
        let server_listing = format!(
            "{MAC_LISTING} V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n"
        );
        assert_eq!(pick_h264_encoder(&server_listing), H264Encoder::Nvenc);
    }

    #[test]
    fn a_description_mentioning_nvenc_is_not_the_encoder() {
        let only_desc = " V....D libx264              mentions h264_nvenc in text (codec h264)\n";
        assert_eq!(pick_h264_encoder(only_desc), H264Encoder::X264);
    }

    #[test]
    fn nvenc_args_are_untouched_on_nvenc() {
        let a = s(&["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "23"]);
        assert_eq!(adapt_h264_encoder_args(a.clone(), H264Encoder::Nvenc), a);
    }

    #[test]
    fn videotoolbox_drops_presets_and_maps_cq() {
        let a = s(&[
            "-vf",
            "format=yuv420p",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-cq",
            "23",
            "-profile:v",
            "high",
            "-level:v",
            "4.0",
        ]);
        assert_eq!(
            adapt_h264_encoder_args(a, H264Encoder::VideoToolbox),
            s(&[
                "-vf",
                "format=yuv420p",
                "-c:v",
                "h264_videotoolbox",
                "-q:v",
                "65",
                "-profile:v",
                "high",
                "-level:v",
                "4.0",
            ])
        );
    }

    #[test]
    fn per_stream_ladder_args_are_adapted() {
        let a = s(&[
            "-c:v:0",
            "h264_nvenc",
            "-preset:v:0",
            "p4",
            "-b:v:0",
            "5000k",
        ]);
        assert_eq!(
            adapt_h264_encoder_args(a.clone(), H264Encoder::VideoToolbox),
            s(&["-c:v:0", "h264_videotoolbox", "-b:v:0", "5000k"])
        );
        assert_eq!(
            adapt_h264_encoder_args(a, H264Encoder::X264),
            s(&[
                "-c:v:0",
                "libx264",
                "-preset:v:0",
                "veryfast",
                "-b:v:0",
                "5000k"
            ])
        );
    }

    #[test]
    fn x264_maps_cq_to_crf() {
        let a = s(&["-c:v", "h264_nvenc", "-cq", "23"]);
        assert_eq!(
            adapt_h264_encoder_args(a, H264Encoder::X264),
            s(&["-c:v", "libx264", "-crf", "23"])
        );
    }

    #[test]
    fn copy_paths_are_untouched_everywhere() {
        let a = s(&["-c:v", "copy", "-c:a", "aac", "-hls_flags", "temp_file"]);
        assert_eq!(
            adapt_h264_encoder_args(a.clone(), H264Encoder::VideoToolbox),
            a
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Apr 30, 2026: corrupt-source-file detection (Hijack S02E05 incident) ---

    #[test]
    fn inspect_ffmpeg_log_detects_ebml_corruption() {
        let log = "frame= 100 fps=23 size= 500kB time=00:00:04 bitrate= 983kbits/s speed=0.95x\n\
            [matroska,webm @ 0x55a8b8b3e780] 0x00 at pos 417448081 (0x18e1c091) invalid as first byte of an EBML number\n\
            frame= 500 fps=24 size= 2000kB time=00:00:20 bitrate= 786kbits/s speed=1.0x\n";
        assert_eq!(
            inspect_ffmpeg_log_for_corruption(log),
            Some("Matroska container corruption (EBML parse error)")
        );
    }

    #[test]
    fn inspect_ffmpeg_log_detects_missing_hevc_ref() {
        let log = "[hevc @ 0x7f8c40000000] Could not find ref with POC 54458, 54456, 54452\n";
        assert_eq!(
            inspect_ffmpeg_log_for_corruption(log),
            Some("HEVC reference frame missing (decoder couldn't reconstruct)")
        );
    }

    #[test]
    fn inspect_ffmpeg_log_detects_excessive_duplication() {
        let log = "frame= 9000 fps=24 q=23.0 size= 450000kB time=00:06:15.00 \
            bitrate=9805.4kbits/s dup=1500 drop=0 speed=1.5x\n";
        assert_eq!(
            inspect_ffmpeg_log_for_corruption(log),
            Some("excessive frame duplication (NVENC fill from missing refs)")
        );
    }

    #[test]
    fn inspect_ffmpeg_log_clean_returns_none() {
        let log = "frame= 9000 fps=24 q=23.0 size= 450000kB time=00:06:15 \
            bitrate=9805kbits/s dup=5 drop=0 speed=1.5x\n";
        assert_eq!(inspect_ffmpeg_log_for_corruption(log), None);
    }

    #[test]
    fn inspect_ffmpeg_log_dup_threshold_is_exclusive_at_100() {
        // Threshold is N > 100. dup=100 should NOT trigger; dup=101 should.
        // Defensive against false positives from normal short scenes.
        let at = "frame= 1000 fps=24 dup=100 drop=0 speed=1x\n";
        let just_above = "frame= 1000 fps=24 dup=101 drop=0 speed=1x\n";
        assert_eq!(inspect_ffmpeg_log_for_corruption(at), None);
        assert!(inspect_ffmpeg_log_for_corruption(just_above).is_some());
    }

    #[test]
    fn inspect_ffmpeg_log_empty_input_returns_none() {
        // Defensive: empty log (e.g. transcode never started) shouldn't
        // panic or false-positive.
        assert_eq!(inspect_ffmpeg_log_for_corruption(""), None);
    }

    // Apr 29, 2026: rotate_ffmpeg_log preserves debug evidence across stream
    // restarts. Apr 28 incident: lost the H.264 5-min-freeze ffmpeg.log when
    // I started a HEVC stream right after — the log had been overwritten by
    // ffmpeg's File::create. These tests pin that the ring rotates correctly
    // and that nothing crashes when files are missing.

    #[test]
    fn test_rotate_creates_dot1_from_existing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("ffmpeg.log");
        std::fs::write(&log, "stream A").unwrap();
        rotate_ffmpeg_log(&log);
        assert!(!log.exists(), "current was rotated away");
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.1")).unwrap(),
            "stream A"
        );
    }

    #[test]
    fn test_rotate_shifts_existing_history() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("ffmpeg.log");
        std::fs::write(&log, "current").unwrap();
        std::fs::write(log.with_extension("log.1"), "older").unwrap();
        std::fs::write(log.with_extension("log.2"), "older2").unwrap();
        rotate_ffmpeg_log(&log);
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.1")).unwrap(),
            "current"
        );
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.2")).unwrap(),
            "older"
        );
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.3")).unwrap(),
            "older2"
        );
    }

    #[test]
    fn test_rotate_drops_oldest_when_at_keep_limit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("ffmpeg.log");
        std::fs::write(&log, "current").unwrap();
        for n in 1..=5 {
            std::fs::write(log.with_extension(format!("log.{n}")), format!("gen{n}")).unwrap();
        }
        rotate_ffmpeg_log(&log);
        // gen5 (the oldest) should be dropped; gen1..gen4 shifted to .2..=.5
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.1")).unwrap(),
            "current"
        );
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.2")).unwrap(),
            "gen1"
        );
        assert_eq!(
            std::fs::read_to_string(log.with_extension("log.5")).unwrap(),
            "gen4"
        );
        // .6 must NOT exist — ring is bounded
        assert!(!log.with_extension("log.6").exists());
    }

    #[test]
    fn test_rotate_no_crash_when_log_missing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("ffmpeg.log");
        // No file exists — rotate should be a no-op, not an error.
        rotate_ffmpeg_log(&log);
        assert!(!log.exists());
        assert!(!log.with_extension("log.1").exists());
    }

    #[test]
    fn test_audio_needs_transcode() {
        assert!(audio_needs_transcode("ac3"));
        assert!(audio_needs_transcode("eac3"));
        assert!(audio_needs_transcode("dts"));
        assert!(audio_needs_transcode("truehd"));
        assert!(audio_needs_transcode("dca"));
        assert!(!audio_needs_transcode("aac"));
        assert!(!audio_needs_transcode("mp3"));
        assert!(!audio_needs_transcode("opus"));
        assert!(!audio_needs_transcode("vorbis"));
    }

    #[test]
    fn test_video_needs_transcode() {
        assert!(video_needs_transcode("hevc"));
        assert!(video_needs_transcode("h265"));
        assert!(video_needs_transcode("vp9"));
        assert!(video_needs_transcode("av1"));
        assert!(!video_needs_transcode("h264"));
        assert!(!video_needs_transcode("mpeg4"));
        assert!(!video_needs_transcode("vp8"));
    }

    #[test]
    fn test_find_intro_returns_none_when_missing() {
        // In test env, ~/.config/spela/intro.mp4 likely doesn't exist
        // This just verifies the function doesn't panic
        let _ = find_intro();
    }

    #[test]
    fn a_windows_subtitle_path_keeps_its_folders_in_a_filter() {
        assert_eq!(
            ffmpeg_filter_path(r"C:\Users\x\subs\tt1_eng.srt", true),
            r"C\:/Users/x/subs/tt1_eng.srt"
        );
        assert_eq!(
            ffmpeg_filter_path("/tmp/en:forced.srt", false),
            r"/tmp/en\:forced.srt"
        );
    }

    #[test]
    fn test_build_hls_nvenc_video_filter_without_subtitles_normalizes_fps() {
        assert_eq!(build_hls_nvenc_video_filter(None), "fps=30,format=yuv420p");
    }

    #[test]
    fn test_build_hls_nvenc_video_filter_with_subtitles_escapes_path_and_normalizes_fps() {
        let path = Path::new("/tmp/Subtitles/en:forced.srt");
        assert_eq!(
            build_hls_nvenc_video_filter(Some(path)),
            "subtitles='/tmp/Subtitles/en\\:forced.srt',fps=30,format=yuv420p"
        );
    }

    #[test]
    fn test_append_hls_fixed_gop_args_pins_six_second_cadence() {
        let mut args = Vec::new();
        append_hls_fixed_gop_args(&mut args);
        assert_eq!(
            args,
            vec![
                "-g",
                "180",
                "-keyint_min",
                "180",
                "-sc_threshold",
                "0",
                "-force_key_frames",
                "expr:gte(t,n_forced*6)",
            ]
        );
    }

    // ===== SRT shifter (Apr 15, 2026 subtitle-sync fix) =====

    #[test]
    fn test_parse_srt_timestamp() {
        assert_eq!(parse_srt_timestamp("00:00:00,000"), Some(0.0));
        assert_eq!(parse_srt_timestamp("00:00:01,500"), Some(1.5));
        assert_eq!(parse_srt_timestamp("00:30:00,000"), Some(1800.0));
        assert_eq!(parse_srt_timestamp("01:03:43,612"), Some(3823.612));
        assert_eq!(parse_srt_timestamp("00:00:12,345"), Some(12.345));
    }

    #[test]
    fn test_parse_srt_timestamp_rejects_malformed() {
        assert_eq!(parse_srt_timestamp(""), None);
        assert_eq!(parse_srt_timestamp("00:00"), None);
        assert_eq!(parse_srt_timestamp("00:00:00"), None); // Missing ,mmm
        assert_eq!(parse_srt_timestamp("xx:yy:zz,aaa"), None);
    }

    #[test]
    fn test_format_srt_timestamp_roundtrip() {
        for secs in [0.0_f64, 1.5, 12.345, 1800.0, 3823.612, 7200.999] {
            let formatted = format_srt_timestamp(secs);
            let reparsed = parse_srt_timestamp(&formatted).unwrap();
            assert!(
                (reparsed - secs).abs() < 0.001,
                "roundtrip lost precision: {} → {} → {}",
                secs,
                formatted,
                reparsed
            );
        }
    }

    #[test]
    fn test_format_srt_timestamp_clamps_negative() {
        // Negative input clamps to 0.0 (protects the output-file format)
        assert_eq!(format_srt_timestamp(-5.0), "00:00:00,000");
    }

    #[test]
    fn test_shift_srt_normalizes_crlf_line_endings() {
        // Apr 18, 2026 incident: OpenSubtitles SRT files use Windows-style
        // \r\n separators, but `split("\n\n")` doesn't match `\r\n\r\n`.
        // Without the .replace("\r\n", "\n") at line 91, the entire file
        // collapses into one block and parsing returns 0 entries → ffmpeg
        // crashes on empty subtitle file → cast fails with blue-icon.
        // Pin the normalization with a CRLF-only fixture.
        let tmp_dir = tempfile::tempdir().unwrap();
        let input_path = tmp_dir.path().join("in.srt");
        let output_path = tmp_dir.path().join("out.srt");
        // CRLF line endings throughout — what OpenSubtitles ships.
        std::fs::write(
            &input_path,
            "1\r\n00:00:05,000 --> 00:00:07,000\r\nHello\r\n\r\n2\r\n00:00:15,000 --> 00:00:18,000\r\nWorld\r\n\r\n",
        )
        .unwrap();

        let kept = shift_srt(&input_path, &output_path, 0.0).unwrap();
        assert_eq!(
            kept, 2,
            "CRLF SRT must parse to 2 entries; pre-Apr-18-fix returned 0"
        );

        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(result.contains("Hello"));
        assert!(result.contains("World"));
    }

    #[test]
    fn test_shift_srt_simple_forward_shift() {
        // Write a tiny SRT, shift by 10s, check output.
        let tmp_dir = std::env::temp_dir().join("spela_srt_test_1");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let input_path = tmp_dir.join("in.srt");
        let output_path = tmp_dir.join("out.srt");
        std::fs::write(
            &input_path,
            "1\n00:00:05,000 --> 00:00:07,000\nHello\n\n2\n00:00:15,500 --> 00:00:18,000\nWorld\n\n",
        )
        .unwrap();

        // Shift by 10s: entry 1 (5-7s) should be dropped (ends before 0),
        // entry 2 (15.5-18s) should be rewritten to (5.5-8s).
        let kept = shift_srt(&input_path, &output_path, 10.0).unwrap();
        assert_eq!(kept, 1, "Only the entry ending after 10s should remain");

        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(
            result.contains("00:00:05,500 --> 00:00:08,000"),
            "Expected shifted timestamp in output, got:\n{result}"
        );
        assert!(result.contains("World"));
        assert!(!result.contains("Hello"));
        // Re-numbered to 1 (was entry 2 in source)
        assert!(result.starts_with("1\n"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_shift_srt_clamps_straddling_entry() {
        // An entry that starts before 0 but ends after 0 should be kept
        // with its start clamped to 0, not dropped.
        let tmp_dir = std::env::temp_dir().join("spela_srt_test_2");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let input_path = tmp_dir.join("in.srt");
        let output_path = tmp_dir.join("out.srt");
        // Entry says 8-12s, shift by 10s → would be (-2, +2). Start clamped to 0.
        std::fs::write(
            &input_path,
            "1\n00:00:08,000 --> 00:00:12,000\nStraddle\n\n",
        )
        .unwrap();

        let kept = shift_srt(&input_path, &output_path, 10.0).unwrap();
        assert_eq!(kept, 1);

        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(
            result.contains("00:00:00,000 --> 00:00:02,000"),
            "Straddling entry should clamp start to 0, got:\n{result}"
        );
        assert!(result.contains("Straddle"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_shift_srt_zero_offset_is_identity_like() {
        // Shifting by 0 should keep all entries with identical timestamps
        // (apart from re-numbering, which starts at 1 anyway).
        let tmp_dir = std::env::temp_dir().join("spela_srt_test_3");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let input_path = tmp_dir.join("in.srt");
        let output_path = tmp_dir.join("out.srt");
        std::fs::write(
            &input_path,
            "1\n00:00:05,000 --> 00:00:07,000\nA\n\n2\n00:00:15,500 --> 00:00:18,000\nB\n\n",
        )
        .unwrap();

        let kept = shift_srt(&input_path, &output_path, 0.0).unwrap();
        assert_eq!(kept, 2);

        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(result.contains("00:00:05,000 --> 00:00:07,000"));
        assert!(result.contains("00:00:15,500 --> 00:00:18,000"));
        assert!(result.contains("A"));
        assert!(result.contains("B"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_shift_srt_multi_line_text_preserved() {
        // Multi-line subtitle text (line 2 and 3 of the entry) must survive
        // the shift without being merged or dropped.
        let tmp_dir = std::env::temp_dir().join("spela_srt_test_4");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let input_path = tmp_dir.join("in.srt");
        let output_path = tmp_dir.join("out.srt");
        std::fs::write(
            &input_path,
            "1\n00:00:30,000 --> 00:00:33,000\n- First line\n- Second line\n\n",
        )
        .unwrap();

        shift_srt(&input_path, &output_path, 10.0).unwrap();
        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(result.contains("- First line"));
        assert!(result.contains("- Second line"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // ===== resolve_subtitle_path_for_seek (the decision tree that wraps shift_srt) =====
    //
    // These tests are THE regression guard against the Apr 15, 2026 subtitle
    // sync bug class. If someone accidentally bypasses the shift in a future
    // transcode_hls refactor (or removes the extracted helper entirely),
    // these tests fail loudly.

    fn resolve_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spela_resolve_test_{}", label));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_resolve_subtitle_none_returns_none() {
        let hls_dir = resolve_temp_dir("none_subs");
        assert!(resolve_subtitle_path_for_seek(None, &hls_dir, None).is_none());
        assert!(resolve_subtitle_path_for_seek(None, &hls_dir, Some(0.0)).is_none());
        assert!(resolve_subtitle_path_for_seek(None, &hls_dir, Some(1800.0)).is_none());
        let _ = std::fs::remove_dir_all(&hls_dir);
    }

    #[test]
    fn test_resolve_subtitle_no_seek_passthrough() {
        // seek_to = None → pass the original path through unchanged.
        let hls_dir = resolve_temp_dir("no_seek");
        let orig = hls_dir.join("orig.srt");
        std::fs::write(&orig, "1\n00:00:05,000 --> 00:00:07,000\nHello\n\n").unwrap();

        let resolved = resolve_subtitle_path_for_seek(Some(&orig), &hls_dir, None).unwrap();
        assert_eq!(resolved, orig);
        assert!(!hls_dir.join("subtitle_shifted.srt").exists());

        let _ = std::fs::remove_dir_all(&hls_dir);
    }

    #[test]
    fn test_resolve_subtitle_zero_seek_passthrough() {
        // seek_to = Some(0.0) is treated as no-seek (cheap optimization).
        // `ss_offset = 0.0` is the default for a non-resume play, and
        // shifting by 0 would be a pointless file-IO round trip.
        let hls_dir = resolve_temp_dir("zero_seek");
        let orig = hls_dir.join("orig.srt");
        std::fs::write(&orig, "1\n00:00:05,000 --> 00:00:07,000\nX\n\n").unwrap();

        let resolved = resolve_subtitle_path_for_seek(Some(&orig), &hls_dir, Some(0.0)).unwrap();
        assert_eq!(resolved, orig);
        assert!(!hls_dir.join("subtitle_shifted.srt").exists());

        let _ = std::fs::remove_dir_all(&hls_dir);
    }

    #[test]
    fn test_resolve_subtitle_positive_seek_uses_shifted() {
        // seek_to = Some(1800) AND subs exist → resolved path MUST be the
        // shifted file, NOT the original. This is the load-bearing assertion
        // that would have caught the Apr 15 subtitle-sync bug.
        let hls_dir = resolve_temp_dir("positive_seek");
        let orig = hls_dir
            .parent()
            .unwrap()
            .join("spela_resolve_positive_seek_orig.srt");
        std::fs::write(
            &orig,
            concat!(
                "1\n00:00:10,000 --> 00:00:12,000\nEarly\n\n",
                "2\n00:30:05,000 --> 00:30:08,000\nAt resume\n\n",
            ),
        )
        .unwrap();

        let resolved = resolve_subtitle_path_for_seek(Some(&orig), &hls_dir, Some(1800.0)).unwrap();
        // CRITICAL: the resolved path must NOT be the original.
        assert_ne!(
            resolved, orig,
            "Regression: resolve_subtitle_path_for_seek returned the ORIGINAL path \
             for seek_to=1800. ffmpeg will desync subtitles by 30 min. \
             Fix: ensure shift_srt is called and its output path is returned."
        );
        assert_eq!(resolved, hls_dir.join("subtitle_shifted.srt"));
        assert!(resolved.exists());
        let shifted_content = std::fs::read_to_string(&resolved).unwrap();
        assert!(
            !shifted_content.contains("Early"),
            "Entries before the seek point must be dropped from shifted SRT"
        );
        assert!(
            shifted_content.contains("At resume"),
            "Entries at/after seek point must survive the shift"
        );
        assert!(
            shifted_content.contains("00:00:05,000"),
            "Shifted entry should have timestamp reduced by the seek offset"
        );

        let _ = std::fs::remove_dir_all(&hls_dir);
        let _ = std::fs::remove_file(&orig);
    }

    #[test]
    fn test_resolve_subtitle_missing_file_passthrough() {
        // Edge case: caller passed a path that doesn't exist. Don't crash —
        // pass through, let the ffmpeg filter chain surface the error.
        let hls_dir = resolve_temp_dir("missing");
        let nonexistent = hls_dir.join("does_not_exist.srt");

        let resolved =
            resolve_subtitle_path_for_seek(Some(&nonexistent), &hls_dir, Some(1800.0)).unwrap();
        assert_eq!(resolved, nonexistent);
        assert!(!hls_dir.join("subtitle_shifted.srt").exists());

        let _ = std::fs::remove_dir_all(&hls_dir);
    }

    #[test]
    fn test_shift_srt_realistic_30_minute_seek() {
        // Scenario: user resumes at 1800s. All subtitles before that should
        // vanish; all subtitles at or after should be shifted back by 1800s.
        let tmp_dir = std::env::temp_dir().join("spela_srt_test_5");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let input_path = tmp_dir.join("in.srt");
        let output_path = tmp_dir.join("out.srt");
        std::fs::write(
            &input_path,
            concat!(
                "1\n00:00:10,000 --> 00:00:12,000\nOpening credits\n\n",
                "2\n00:15:00,000 --> 00:15:03,000\nMidway dialogue\n\n",
                "3\n00:30:05,000 --> 00:30:08,000\nAt resume point\n\n",
                "4\n00:45:00,000 --> 00:45:04,000\nNear the end\n\n",
            ),
        )
        .unwrap();

        let kept = shift_srt(&input_path, &output_path, 1800.0).unwrap();
        assert_eq!(kept, 2, "Only entries 3 and 4 should survive a 1800s shift");

        let result = std::fs::read_to_string(&output_path).unwrap();
        assert!(!result.contains("Opening credits"));
        assert!(!result.contains("Midway dialogue"));
        assert!(result.contains("At resume point"));
        assert!(result.contains("Near the end"));

        // Entry 3 at source 30:05 → output 00:05 (5s after shift)
        assert!(result.contains("00:00:05,000 --> 00:00:08,000"));
        // Entry 4 at source 45:00 → output 15:00
        assert!(result.contains("00:15:00,000 --> 00:15:04,000"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

#[cfg(test)]
mod probe_of_a_partial_file_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::time::{Duration, Instant};

    /// A download with `here` bytes of its beginning, some further in, and a gap between.
    fn partial(dir: &std::path::Path, here: usize) -> std::path::PathBuf {
        let p = dir.join(format!("{here}.mkv"));
        let mut f = std::fs::File::create(&p).unwrap();
        // The first bytes of a Matroska file, so ffprobe settles on the format.
        f.write_all(&[0x1A, 0x45, 0xDF, 0xA3]).unwrap();
        f.write_all(&vec![1u8; here - 4]).unwrap();
        f.seek(SeekFrom::Start(300 * 1024 * 1024)).unwrap();
        f.write_all(&vec![1u8; 1024 * 1024]).unwrap();
        f.set_len(24 * 1024 * 1024 * 1024).unwrap();
        p
    }

    /// A real video whose end is missing, as a download has it: ffprobe on the file itself
    /// reads through the gap, and on its first megabyte answers at once.
    #[tokio::test]
    async fn the_first_megabyte_of_a_download_tells_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=640x360:rate=25,noise=alls=60:allf=t")
            .args(["-t", "12", "-c:v", "mpeg4", "-b:v", "8M"])
            .arg(&whole)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            return; // no ffmpeg here
        }
        let bytes = std::fs::read(&whole).unwrap();
        assert!(bytes.len() > 3 * 1024 * 1024, "{}", bytes.len());
        let early = dir.path().join("early.mkv");
        let mut f = std::fs::File::create(&early).unwrap();
        f.write_all(&bytes[..2 * 1024 * 1024]).unwrap();
        f.set_len(8 * 1024 * 1024 * 1024).unwrap();
        if crate::disk::contiguous_from(&early, 0).is_none_or(|n| n > 64 * 1024 * 1024) {
            return; // this file system does not tell where the gaps are
        }
        let asked = Instant::now();
        let secs = probe_duration(&early).await.unwrap();
        assert!((11.5..12.5).contains(&secs), "{secs}");
        let q = probe_media_quality(&early).await.unwrap();
        assert_eq!((q.width, q.height), (640, 360));
        // The bitrate is of the whole file, not of the part that is here.
        let expect = 8.0 * 8.0 * 1024f64.powi(3) / secs;
        assert!((q.bitrate_bps as f64 / expect - 1.0).abs() < 0.02);
        assert!(
            asked.elapsed() < Duration::from_secs(4),
            "{:?}",
            asked.elapsed()
        );
    }

    #[tokio::test]
    async fn a_file_is_not_probed_before_its_beginning_is_here() {
        let dir = tempfile::tempdir().unwrap();
        let early = partial(dir.path(), 700 * 1024);
        if crate::disk::contiguous_from(&early, 0).is_none() {
            return; // this file system does not tell where the gaps are
        }
        assert!(!opening_is_here(&early));
        let asked = Instant::now();
        assert!(probe_duration(&early).await.is_none());
        assert!(probe_media_quality(&early).await.is_none());
        assert!(asked.elapsed() < Duration::from_millis(500));

        assert!(opening_is_here(&partial(dir.path(), 17 * 1024 * 1024)));
        let small = dir.path().join("small.mkv");
        std::fs::write(&small, [1u8; 700]).unwrap();
        assert!(opening_is_here(&small), "a whole small file is all here");
        assert!(!opening_is_here(&dir.path().join("none.mkv")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_probe_that_does_not_answer_is_stopped() {
        let asked = Instant::now();
        let mut slow = tokio::process::Command::new("sleep");
        slow.arg("30");
        assert!(run_probe(&mut slow, None, Duration::from_millis(200))
            .await
            .is_none());
        assert!(asked.elapsed() < Duration::from_secs(3));
    }
}
