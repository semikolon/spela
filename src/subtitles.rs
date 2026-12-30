use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};

const OPENSUBTITLES_V3: &str = "https://opensubtitles-v3.strem.io/subtitles";

/// Apr 28, 2026: ISO 639-1 → ISO 639-2 mapping for embedded-track matching.
/// MKV/Matroska conventionally tags subtitle streams with 3-letter codes
/// (eng/ger/spa/fre/...) while spela's CLI/config uses 2-letter codes
/// (en/de/es/fr/...). Without this translation, we never match an embedded
/// track and fall straight through to OpenSubtitles.
fn iso639_1_to_2(lang: &str) -> &str {
    match lang {
        "en" => "eng",
        "de" => "ger",
        "es" => "spa",
        "fr" => "fre",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "ja" => "jpn",
        "ko" => "kor",
        "zh" => "chi",
        "ar" => "ara",
        "nl" => "dut",
        "sv" => "swe",
        "no" => "nor",
        "da" => "dan",
        "fi" => "fin",
        "pl" => "pol",
        "tr" => "tur",
        "cs" => "cze",
        "el" => "gre",
        "he" => "heb",
        "hi" => "hin",
        "hu" => "hun",
        "id" => "ind",
        "th" => "tha",
        "vi" => "vie",
        "uk" => "ukr",
        // Pass through anything else verbatim — the user might already be
        // using a 3-letter code, or the source might use an exotic tag.
        other => other,
    }
}

/// Apr 28, 2026: Try to extract an English-translation subtitle track from
/// the source MKV. Returns `Ok(true)` if we successfully wrote a non-trivial
/// SRT file to `dest`. Caller should then fall back to OpenSubtitles on
/// `Ok(false)` or `Err(_)`.
///
/// Preference order is shaped by what Apple TV+ / streaming WEB-DLs ship:
///
///  1. **Forced track** (`disposition.forced=1`) — only translates
///     non-primary-language dialogue (e.g., German speech inside an
///     English-language show like Hijack). This is what the user actually
///     wants for Hijack S2E1: subtitles appear ONLY when characters speak
///     German, no captions for the English speech they can already hear.
///     Apple TV+ marks this track `default=1` for shows with foreign-
///     language passages — that's how it knows to auto-display.
///  2. **Full non-SDH track** — translates everything (English + foreign).
///     Used when the show has no foreign passages (forced track absent or
///     empty), so we still get something useful to burn in.
///  3. **SDH track** — fallback if neither of the above. SDH includes
///     ambient sound notations like "[airplane passing overhead]" plus
///     speaker IDs, which some users dislike for general viewing — but
///     it's better than no subtitles, and SOME SDH tracks DO include
///     foreign-language translations alongside the captions.
///
/// Bug this fixes (Apr 28, 2026): OpenSubtitles' English file for Hijack
/// S2E1 was an SDH variant that NOTATES "[in German]" / "[officers speak
/// German]" without translating, because that's what SDH is FOR (deaf
/// viewers can't hear the language to know what's said). Apple TV+'s
/// own forced track DOES translate the German. Extracting the embedded
/// forced track gets the user the translation Apple shipped originally.
async fn extract_embedded_subtitle(source: &Path, lang: &str, dest_srt: &Path) -> Result<bool> {
    use tokio::process::Command;

    // ffprobe and ffmpeg would read through everything still missing from a download.
    if !crate::transcode::opening_is_here(source) {
        return Ok(false);
    }

    // List subtitle streams in the source.
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_streams",
            "-select_streams",
            "s",
        ])
        .arg(source)
        .output()
        .await?;

    if !probe.status.success() {
        anyhow::bail!("ffprobe failed: {}", String::from_utf8_lossy(&probe.stderr));
    }

    let probe_json: Value = serde_json::from_slice(&probe.stdout)?;
    let streams = match probe_json["streams"].as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return Ok(false),
    };

    let lang_iso2 = iso639_1_to_2(lang);

    // Helper: does this stream's language tag match the requested lang?
    let stream_lang_matches = |s: &&Value| -> bool {
        s["tags"]["language"]
            .as_str()
            .map(|l| l.eq_ignore_ascii_case(lang_iso2))
            .unwrap_or(false)
    };

    let title_contains_sdh = |s: &&Value| -> bool {
        s["tags"]["title"]
            .as_str()
            .map(|t| t.to_uppercase().contains("SDH") || t.to_uppercase().contains("HEARING"))
            .unwrap_or(false)
    };

    // Tier 1: forced + matching language
    let forced = streams
        .iter()
        .find(|s| stream_lang_matches(s) && s["disposition"]["forced"].as_i64() == Some(1));

    // Tier 2: matching language, NOT forced, NOT SDH (full clean translation)
    let full = streams.iter().find(|s| {
        stream_lang_matches(s)
            && s["disposition"]["forced"].as_i64() != Some(1)
            && !title_contains_sdh(s)
    });

    // Tier 3: SDH fallback (still better than nothing)
    let sdh = streams
        .iter()
        .find(|s| stream_lang_matches(s) && title_contains_sdh(s));

    for (label, candidate) in [("forced", forced), ("full", full), ("sdh", sdh)] {
        let Some(stream) = candidate else { continue };
        let Some(abs_idx) = stream["index"].as_i64() else {
            continue;
        };

        // Extract this track via ffmpeg.
        let map_arg = format!("0:{abs_idx}");
        let out = Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(source)
            .args(["-map", &map_arg, "-c:s", "srt"])
            .arg(dest_srt)
            // The play path bounds and cancels this fetch by dropping it; the
            // extraction must stop with it instead of reading on to the end of the file.
            .kill_on_drop(true)
            .output()
            .await?;

        if !out.status.success() {
            tracing::warn!(
                "embedded subtitle extract via {label} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            continue;
        }

        // Verify the file has meaningful content. A forced track with no
        // foreign passages in this episode could legitimately be near-empty,
        // in which case fall through to the next tier.
        let size = std::fs::metadata(dest_srt).map(|m| m.len()).unwrap_or(0);
        if size > 200 {
            tracing::info!(
                "Subtitles extracted from source MKV (track {abs_idx}, {label}, {size} bytes)"
            );
            return Ok(true);
        } else {
            tracing::info!(
                "Subtitle track {abs_idx} ({label}) too small ({size} bytes) — trying next tier"
            );
        }
    }

    Ok(false)
}

/// Does the file carry a subtitle track in this language itself, as text or as images? Read from
/// its header, so it costs the same for a large file.
pub async fn has_embedded_track(source: &Path, lang: &str) -> bool {
    if !crate::transcode::opening_is_here(source) {
        return false;
    }
    let probe = tokio::process::Command::new("ffprobe")
        .args(["-v", "quiet", "-print_format", "json", "-show_streams"])
        .args(["-select_streams", "s"])
        .arg(source)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(5), probe).await {
        Ok(Ok(out)) => serde_json::from_slice(&out.stdout)
            .is_ok_and(|streams: Value| lists_language(&streams, lang)),
        _ => false,
    }
}

fn lists_language(probe: &Value, lang: &str) -> bool {
    let want = iso639_1_to_2(lang);
    probe["streams"].as_array().is_some_and(|streams| {
        streams.iter().any(|s| {
            s["tags"]["language"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(want))
        })
    })
}

/// Fetch subtitles. Apr 28, 2026: now prefers the source MKV's embedded
/// English-translation track over OpenSubtitles when a local source file
/// is provided and contains a usable track. Falls back to the original
/// OpenSubtitles fetch if extraction yields no usable file.
///
/// `source_path` — path to the source media file (typically the MKV from
/// webtorrent download). Pass `None` to skip embedded extraction.
pub async fn fetch_subtitles(
    client: &reqwest::Client,
    imdb_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
    lang: &str,
    media_dir: &Path,
    source_path: Option<&Path>,
) -> Result<Option<PathBuf>> {
    // Apr 28, 2026: try the source MKV's embedded forced/non-SDH track first.
    // Apple TV+ / streaming WEB-DL releases ship purpose-built tracks that
    // translate foreign-language passages (e.g., German speech in Hijack
    // S2E1) — OpenSubtitles' English file is frequently an SDH variant
    // that only NOTATES "[in German]" without translating. Embedded > OS
    // for any English-translation use case where the source has tracks.
    if let Some(src) = source_path {
        if src.exists() {
            std::fs::create_dir_all(media_dir)?;
            let srt_path = media_dir.join(format!("subtitle_{}.srt", lang));
            match extract_embedded_subtitle(src, lang, &srt_path).await {
                Ok(true) => {
                    let srt_text = std::fs::read_to_string(&srt_path).unwrap_or_default();
                    let vtt_text = srt_to_vtt(&srt_text);
                    let vtt_path = media_dir.join(format!("subtitle_{}.vtt", lang));
                    std::fs::write(&vtt_path, &vtt_text)?;
                    return Ok(Some(vtt_path));
                }
                Ok(false) => {
                    tracing::info!(
                        "No usable embedded {lang} subtitle track in source MKV — falling back to OpenSubtitles"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Embedded subtitle extraction errored: {e} — falling back to OpenSubtitles"
                    );
                }
            }
        } else {
            tracing::debug!("Source path {src:?} does not exist — skipping embedded extraction");
        }
    }

    let (id, media_type) = match (season, episode) {
        (Some(s), Some(e)) => (format!("{}:{}:{}", imdb_id, s, e), "series"),
        _ => (imdb_id.to_string(), "movie"),
    };

    let url = format!("{}/{}/{}.json", OPENSUBTITLES_V3, media_type, id);
    let resp: Value = match client.get(crate::outside::url(&url)).send().await {
        Ok(r) if r.status().is_success() => r.json().await?,
        _ => return Ok(None),
    };

    let subs = resp["subtitles"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|s| s["lang"].as_str() == Some(lang))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if subs.is_empty() {
        return Ok(None);
    }

    let sub_url = match subs[0]["url"].as_str() {
        Some(u) => u,
        None => return Ok(None),
    };

    let srt_text = match client.get(crate::outside::url(sub_url)).send().await {
        Ok(r) if r.status().is_success() => r.text().await?,
        _ => return Ok(None),
    };

    // Save the raw external SRT.
    std::fs::create_dir_all(media_dir)?;
    let srt_path = media_dir.join(format!("subtitle_{}.srt", lang));
    std::fs::write(&srt_path, &srt_text)?;

    // 2026-07-04: an external OpenSubtitles SRT is NOT guaranteed to share this
    // release's timeline — it can be off by a constant offset, a framerate
    // ratio (23.976↔25), or cut differently. When we have the local source
    // file, ALIGN it against the media (via `alass`) before burn-in so the
    // subtitles stay in sync with the audio. No local source (partial torrent
    // HTTP stream) → no alignment reference → burn as-fetched. Full rationale:
    // docs/subtitle_sync_research_2026_07_04.md.
    if let Some(src) = source_path {
        if src.exists() {
            let aligned = media_dir.join(format!("subtitle_{}.aligned.srt", lang));
            if align_srt_with_alass(src, &srt_path, &aligned, media_dir).await {
                // do_play burns `subtitle_{lang}.srt`, so replace it in place.
                let _ = std::fs::rename(&aligned, &srt_path);
            }
        }
    }

    // Convert the (now possibly-aligned) SRT to VTT for the Cast Receiver path.
    let final_srt = std::fs::read_to_string(&srt_path).unwrap_or(srt_text);
    let vtt_text = srt_to_vtt(&final_srt);
    let vtt_path = media_dir.join(format!("subtitle_{}.vtt", lang));
    std::fs::write(&vtt_path, &vtt_text)?;

    Ok(Some(vtt_path))
}

/// 2026-07-04: locate the alass binary. `cargo install alass-cli` installs it
/// as `alass-cli` (some distro packages call it `alass`). Prefers
/// `~/.cargo/bin/alass-cli`, then those names on PATH. If none runs, the caller
/// degrades gracefully to the unaligned SRT.
fn alass_binary() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        for name in ["alass-cli", "alass"] {
            let p = PathBuf::from(&home).join(".cargo/bin").join(name);
            if p.exists() {
                return p;
            }
        }
    }
    PathBuf::from("alass-cli")
}

/// Align an external SRT against the media timeline with `alass`
/// (kaegi/alass — VAD speech-activity + dynamic-programming search over
/// offset + framerate). Returns true iff a non-trivial aligned file was
/// written to `out_srt`.
///
/// Reference preference (docs/subtitle_sync_research_2026_07_04.md):
///   1. An embedded TEXT subtitle track (any language) → sub-to-sub align,
///      <1s, most accurate (no audio decode).
///   2. Else the source media file → alass extracts audio itself (~5-10s CPU).
///
/// `--no-split` (`-l`): release files have no ad-breaks, so offset+framerate-
/// only is the correct model, faster, and avoids over-segmentation. Any failure
/// (alass missing, non-zero exit, trivial output) returns false → caller keeps
/// the unaligned SRT (never worse than today's behaviour).
async fn align_srt_with_alass(
    source: &Path,
    external_srt: &Path,
    out_srt: &Path,
    work_dir: &Path,
) -> bool {
    use tokio::process::Command;

    let alass = alass_binary();

    // Prefer an embedded text-subtitle track as the reference (fast + accurate,
    // no audio decode). Fall back to the media file (alass extracts audio).
    let reference = match extract_any_text_subtitle_ref(source, work_dir).await {
        Some(p) => p,
        None => source.to_path_buf(),
    };

    // 2026-07-04: correctness-first cap (Fredrik: "use alass even if it
    // requires a few more seconds ... get everything super correct"). The
    // fast path (densest embedded text-subtitle reference → sub-to-sub align)
    // finishes in ~2-3s and returns immediately — the ceiling never bites it.
    // The slow path (no embedded text track → alass decodes the WHOLE file's
    // audio for VAD, ~23s on a 50-min episode) is the only case that needs
    // the headroom; a wrong-release SRT burned unaligned desyncs by minutes
    // (Silo S03E01: 6-min offset), which is far worse than a ~20s wait once
    // per file. On timeout we keep the raw SRT. `kill_on_drop` reaps alass
    // when the future is dropped. (Follow-up: cache the aligned SRT so
    // re-plays skip alignment entirely.)
    let alass_fut = Command::new(&alass)
        .arg("--no-split")
        .arg(&reference)
        .arg(external_srt)
        .arg(out_srt)
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(30), alass_fut).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("alass alignment exceeded 30s — using unaligned SRT");
            return false;
        }
    };

    match out {
        Ok(o) if o.status.success() => {
            let size = std::fs::metadata(out_srt).map(|m| m.len()).unwrap_or(0);
            if size > 50 {
                tracing::info!("alass aligned external subtitle ({size} bytes)");
                true
            } else {
                tracing::warn!(
                    "alass produced trivial output ({size} bytes) — keeping unaligned SRT"
                );
                false
            }
        }
        Ok(o) => {
            tracing::warn!(
                "alass alignment failed (keeping unaligned SRT): {}",
                String::from_utf8_lossy(&o.stderr)
            );
            false
        }
        Err(e) => {
            tracing::debug!("alass not runnable ({e}) — keeping unaligned SRT");
            false
        }
    }
}

/// Extract ANY embedded TEXT subtitle track (first non-image track) to an SRT
/// for use as a fast, audio-free alignment reference. Image tracks (PGS/VobSub,
/// which carry `width`/`height`) are skipped — they can't be `-c:s srt`'d.
/// Writes into `work_dir` (spela-owned, writable) — the source may live on a
/// read-only library drive. Returns the ref path on non-trivial output.
async fn extract_any_text_subtitle_ref(source: &Path, work_dir: &Path) -> Option<PathBuf> {
    use tokio::process::Command;

    if !crate::transcode::opening_is_here(source) {
        return None;
    }

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_streams",
            "-select_streams",
            "s",
        ])
        .arg(source)
        .output()
        .await
        .ok()?;
    if !probe.status.success() {
        return None;
    }
    let j: Value = serde_json::from_slice(&probe.stdout).ok()?;
    let streams = j["streams"].as_array()?;
    // Text tracks (no width/height → not image-based PGS/VobSub, which can't
    // be `-c:s srt`'d), ordered NON-FORCED FIRST. A sparse FORCED track
    // (signs/foreign-dialogue only, ~8 cues) is a terrible alass reference —
    // its handful of cues yields a near-zero WRONG shift that silently leaves
    // a wrong-release external SRT unaligned (Silo S03E01 2026-07-04:
    // forced-French 8-cue → -0.8s WRONG vs full-French 663-cue → -5:55
    // correct). Extract candidates ONE AT A TIME (subtitle demux reads the
    // whole container, ~2-3s each on a 50-min episode) and STOP at the first
    // dense track — extracting ALL tracks to find the max was a ~16s
    // "Preparing video…" regression on multi-track MULTI releases.
    let mut candidates: Vec<i64> = Vec::new();
    let mut forced: Vec<i64> = Vec::new();
    for s in streams {
        let is_text = s["width"].as_i64().is_none() && s["height"].as_i64().is_none();
        if !is_text {
            continue;
        }
        let Some(idx) = s["index"].as_i64() else {
            continue;
        };
        if s["disposition"]["forced"].as_i64().unwrap_or(0) == 1 {
            forced.push(idx);
        } else {
            candidates.push(idx);
        }
    }
    candidates.extend(forced); // forced tracks only as a last resort
    if candidates.is_empty() {
        return None;
    }

    for (n, idx) in candidates.iter().take(8).enumerate() {
        let cand = work_dir.join(format!(".alass_ref_{n}.srt"));
        let ok = Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(source)
            .args(["-map", &format!("0:{idx}"), "-c:s", "srt"])
            .arg(&cand)
            .kill_on_drop(true)
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            if let Ok(content) = std::fs::read_to_string(&cand) {
                // A genuinely dense track is a good timing ruler; stop here.
                if content.matches(" --> ").count() >= 20 {
                    return Some(cand);
                }
            }
        }
    }
    // No dense text track → caller falls back to the audio-VAD reference,
    // which handles the offset correctly (just slower).
    None
}

/// Convert SRT subtitle format to WebVTT.
fn srt_to_vtt(srt: &str) -> String {
    let mut vtt = String::from("WEBVTT\n\n");
    for line in srt.lines() {
        // SRT uses comma for milliseconds, VTT uses dot
        if line.contains(" --> ") {
            vtt.push_str(&line.replace(',', "."));
        } else {
            vtt.push_str(line);
        }
        vtt.push('\n');
    }
    vtt
}

/// A subtitle file lying beside one of the household's own films, as UTF-8 in
/// `media_dir`. `film.sv.srt` wins over `film.srt`, which wins over `film.en.srt`.
/// Files that are not UTF-8 are read as Latin-1, which older Swedish ones are.
pub fn sidecar_subtitle(film: &Path, media_dir: &Path) -> Option<PathBuf> {
    let stem = film.file_stem()?.to_str()?;
    let dir = film.parent()?;
    let bytes = [".sv.srt", ".swe.srt", ".srt", ".en.srt", ".eng.srt"]
        .iter()
        .find_map(|end| std::fs::read(dir.join(format!("{stem}{end}"))).ok())?;
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
    let out = media_dir.join("subtitle_sidecar.srt");
    std::fs::write(&out, text.trim_start_matches('\u{feff}')).ok()?;
    Some(out)
}

#[cfg(test)]
mod sidecar_tests {
    use super::sidecar_subtitle;

    #[test]
    fn a_swedish_file_beside_the_film_wins_and_old_encodings_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let film = dir.path().join("Film (2020).mkv");
        assert!(sidecar_subtitle(&film, dir.path()).is_none());
        std::fs::write(dir.path().join("Film (2020).en.srt"), "Hello").unwrap();
        std::fs::write(dir.path().join("Film (2020).sv.srt"), b"Hej d\xe5").unwrap();
        let out = sidecar_subtitle(&film, dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(out).unwrap(), "Hej då");
    }
}

#[cfg(test)]
mod tests {
    use super::{iso639_1_to_2, lists_language, srt_to_vtt};

    /// What ffprobe says of two of the tracks of the Ahsoka S01E08 remux whose subtitles spela
    /// read 24 GB for, twice at once, while VLC stood waiting (2026-12-30).
    #[test]
    fn a_track_in_the_language_is_found_whatever_its_kind() {
        let probe = serde_json::json!({"streams": [
            {"index": 16, "codec_name": "subrip", "disposition": {"default": 0, "forced": 0},
             "tags": {"language": "eng", "title": "English"}},
            {"index": 17, "codec_name": "hdmv_pgs_subtitle", "tags": {"language": "eng", "title": "English (SDH)"}},
        ]});
        assert!(lists_language(&probe, "eng"));
        assert!(lists_language(&probe, "en"));
        assert!(!lists_language(&probe, "swe"));
        assert!(!lists_language(&serde_json::json!({"streams": []}), "eng"));
        assert!(!lists_language(&serde_json::json!({}), "eng"));
    }

    /// OpenSubtitles takes ISO 639-2, spela's config and TMDB speak 639-1, and a wrong
    /// code does not error — it silently fetches nothing, or the wrong language.
    #[test]
    fn language_codes_map_to_the_three_letter_form() {
        assert_eq!(iso639_1_to_2("en"), "eng");
        assert_eq!(iso639_1_to_2("sv"), "swe");
        assert_eq!(iso639_1_to_2("da"), "dan");
        assert_eq!(iso639_1_to_2("ja"), "jpn");
        assert_eq!(iso639_1_to_2("ko"), "kor");
    }

    /// A code that is ALREADY 639-2 must pass through untouched rather than being
    /// mangled — callers legitimately pass "eng" directly (the VLC sub endpoint does).
    #[test]
    fn an_already_three_letter_code_passes_through() {
        assert_eq!(iso639_1_to_2("eng"), "eng");
        assert_eq!(iso639_1_to_2("swe"), "swe");
        assert_eq!(iso639_1_to_2("zz"), "zz");
        assert_eq!(iso639_1_to_2(""), "");
    }

    #[test]
    fn vtt_has_the_required_header() {
        // A WebVTT file without this exact opening is rejected outright by browsers.
        let out = srt_to_vtt("1\n00:00:01,000 --> 00:00:02,000\nHej\n");
        assert!(out.starts_with("WEBVTT\n\n"), "got: {out:?}");
    }

    /// SRT separates milliseconds with a comma, WebVTT with a dot. Only the TIMING
    /// lines may be rewritten — a comma inside dialogue must survive, or every subtitle
    /// containing a comma is quietly corrupted.
    #[test]
    fn only_timing_commas_become_dots() {
        let srt = "1\n00:00:01,500 --> 00:00:02,750\nWell, hello, there\n";
        let out = srt_to_vtt(srt);
        assert!(out.contains("00:00:01.500 --> 00:00:02.750"));
        assert!(
            out.contains("Well, hello, there"),
            "dialogue commas must be untouched: {out:?}"
        );
    }

    /// CRLF is the common wire format for SRT files and the documented source of a past
    /// parsing bug. `lines()` must absorb it so no stray carriage return reaches the VTT.
    #[test]
    fn crlf_input_produces_clean_lf_output() {
        let srt = "1\r\n00:00:01,000 --> 00:00:02,000\r\nHej\r\n";
        let out = srt_to_vtt(srt);
        assert!(!out.contains('\r'), "carriage return leaked: {out:?}");
        assert!(out.contains("00:00:01.000 --> 00:00:02.000"));
    }

    #[test]
    fn empty_input_still_yields_a_valid_header() {
        assert_eq!(srt_to_vtt(""), "WEBVTT\n\n");
    }

    /// Multi-cue files must keep their blank-line separators, which is what delimits
    /// cues; losing them merges every subtitle into one.
    #[test]
    fn cue_separation_survives() {
        let srt =
            "1\n00:00:01,000 --> 00:00:02,000\nOne\n\n2\n00:00:03,000 --> 00:00:04,000\nTwo\n";
        let out = srt_to_vtt(srt);
        assert!(out.contains("One\n\n2"), "cue separator lost: {out:?}");
        assert!(out.contains("00:00:03.000 --> 00:00:04.000"));
    }
}
