//! A television on the home network as a play target, over DLNA/UPnP
//! AVTransport. The TV fetches the file from spela itself and needs no app.
//! Built against Samsung sets, which take an external `.srt` through the
//! `CaptionInfoEx` element and the `CaptionInfo.sec` response header.

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
pub const DLNA_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

pub fn mime_for(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        _ => "video/mp4",
    }
}

/// An `.srt` as the TV reads it: UTF-8 with a byte order mark. Without the mark
/// å, ä and ö come out wrong; files that are not UTF-8 are read as Latin-1.
pub fn srt_for_tv(raw: &[u8]) -> Vec<u8> {
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let text = match std::str::from_utf8(raw) {
        Ok(t) => t.to_string(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    };
    let mut out = b"\xef\xbb\xbf".to_vec();
    out.extend_from_slice(text.as_bytes());
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The text between `<tag>` and `</tag>`, or empty.
pub fn field<'a>(xml: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split_once(&open)
        .and_then(|(_, rest)| rest.split_once(&close))
        .map(|(value, _)| value.trim())
        .unwrap_or("")
}

/// The AVTransport control address listed in a renderer's description.
pub fn control_url(description_url: &str, xml: &str) -> Result<String> {
    let block = xml
        .split("<service>")
        .find(|b| b.contains(AVT))
        .context("the device offers no AVTransport service")?;
    let path = field(block, "controlURL");
    if path.is_empty() {
        return Err(anyhow!("the device's AVTransport has no control address"));
    }
    Ok(reqwest::Url::parse(description_url)?
        .join(path)?
        .to_string())
}

pub fn metadata(title: &str, video_url: &str, sub_url: Option<&str>, mime: &str) -> String {
    let subs = sub_url
        .map(|s| {
            let s = escape(s);
            format!(
                "<res protocolInfo=\"http-get:*:text/srt:*\">{s}</res>\
                 <sec:CaptionInfoEx sec:type=\"srt\">{s}</sec:CaptionInfoEx>\
                 <sec:CaptionInfo sec:type=\"srt\">{s}</sec:CaptionInfo>"
            )
        })
        .unwrap_or_default();
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" xmlns:sec=\"http://www.sec.co.kr/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title>\
         <upnp:class>object.item.videoItem</upnp:class>\
         <res protocolInfo=\"http-get:*:{mime}:{DLNA_FEATURES}\">{}</res>{subs}</item></DIDL-Lite>",
        escape(title),
        escape(video_url)
    )
}

async fn soap(client: &reqwest::Client, control: &str, action: &str, args: &str) -> Result<String> {
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{AVT}\"><InstanceID>0</InstanceID>{args}</u:{action}></s:Body></s:Envelope>"
    );
    let response = client
        .post(control)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPACTION", format!("\"{AVT}#{action}\""))
        .body(body)
        .send()
        .await
        .with_context(|| format!("the TV did not answer {action}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "the TV refused {action}: {status} {}",
            field(&text, "errorDescription")
        ));
    }
    Ok(text)
}

/// Which audio track to keep, counted among the audio tracks, when the TV would
/// otherwise play the wrong one: it takes the first and offers no choice.
/// `languages` are the tracks' tags in file order, `wanted` e.g. `en,eng`.
pub fn audio_to_keep(languages: &[String], wanted: &str) -> Option<usize> {
    let fits = |tag: &String| wanted.split(',').any(|w| w.eq_ignore_ascii_case(tag));
    match languages.iter().position(fits) {
        Some(0) | None => None,
        found => found,
    }
}

/// `H:MM:SS` as the TV reports it, in seconds.
pub fn clock_secs(text: &str) -> Option<f64> {
    let mut parts = text.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// What the TV is on: the address it was given, how far into it, and its length.
pub async fn position(description_url: &str) -> Result<(String, f64, Option<f64>)> {
    let (client, control) = connect(description_url).await?;
    let xml = soap(&client, &control, "GetPositionInfo", "").await?;
    Ok((
        field(&xml, "TrackURI").to_string(),
        clock_secs(field(&xml, "RelTime")).unwrap_or(0.0),
        clock_secs(field(&xml, "TrackDuration")).filter(|d| *d > 0.0),
    ))
}

/// The last keyframe at or before `at`: a copy without re-encoding can only
/// start on one, and the subtitles have to be moved by exactly that much.
pub async fn keyframe_before(source: &str, at: f64) -> Result<f64> {
    let probe = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
        ])
        .args(["-read_intervals", &format!("{}%{at}", (at - 60.0).max(0.0))])
        .args(["-show_entries", "frame=pts_time", "-of", "csv=p=0", source])
        .kill_on_drop(true)
        .output()
        .await
        .context("ffprobe did not run")?;
    Ok(last_at_or_before(&String::from_utf8_lossy(&probe.stdout), at).unwrap_or(at))
}

fn last_at_or_before(lines: &str, at: f64) -> Option<f64> {
    lines
        .lines()
        .filter_map(|l| l.split(',').next()?.trim().parse::<f64>().ok())
        .filter(|t| *t <= at)
        .fold(None, |best, t| Some(best.map_or(t, |b: f64| b.max(t))))
}

/// When `source` needs it, write a copy into `dir` holding only the wanted
/// sound, and/or starting `from` seconds in (no re-encoding), and return its
/// path. A source still downloading makes this take as long as the download.
pub async fn copy_for_tv(
    source: &str,
    wanted: &str,
    from: f64,
    dir: &Path,
) -> Result<Option<PathBuf>> {
    let probe = tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a", "-show_entries"])
        .args([
            "stream=index:stream_tags=language",
            "-of",
            "csv=p=0",
            source,
        ])
        .kill_on_drop(true)
        .output()
        .await
        .context("ffprobe did not run")?;
    let languages: Vec<String> = String::from_utf8_lossy(&probe.stdout)
        .lines()
        .map(|l| l.split(',').nth(1).unwrap_or("").trim().to_string())
        .collect();
    let track = match audio_to_keep(&languages, wanted) {
        Some(track) => track,
        None if from > 0.0 => 0,
        None => return Ok(None),
    };
    // Earlier copies go; one the TV is still reading stays until next time.
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("tv-copy-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let stamp = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
    let copy = dir.join(format!("tv-copy-{stamp}.mkv"));
    // ffmpeg starts on the keyframe BEFORE the time asked for when asked for a
    // keyframe's own time (the frames are stored out of order), so ask past it.
    let status = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-ss", &format!("{:.3}", from + 0.5)])
        .args(["-i", source, "-map", "0:v:0", "-map"])
        .arg(format!("0:a:{track}"))
        .args(["-c", "copy", "-map_metadata", "-1"])
        .arg(&copy)
        .kill_on_drop(true)
        .status()
        .await
        .context("ffmpeg did not run")?;
    anyhow::ensure!(status.success(), "could not make the copy for the TV");
    Ok(Some(copy))
}

/// Pause, resume or stop whatever the renderer is playing.
pub async fn control(description_url: &str, action: &str) -> Result<()> {
    let (name, args) = match action {
        "play" => ("Play", "<Speed>1</Speed>"),
        "pause" => ("Pause", ""),
        "stop" => ("Stop", ""),
        _ => return Err(anyhow!("unknown action")),
    };
    let (client, control) = connect(description_url).await?;
    soap(&client, &control, name, args).await.map(drop)
}

async fn connect(description_url: &str) -> Result<(reqwest::Client, String)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let xml = client
        .get(description_url)
        .send()
        .await
        .context("the TV does not answer; is it on?")?
        .text()
        .await?;
    let control = control_url(description_url, &xml)?;
    Ok((client, control))
}

/// Start `video_url` on the renderer described at `description_url`.
pub async fn play(
    description_url: &str,
    title: &str,
    video_url: &str,
    sub_url: Option<&str>,
    mime: &str,
) -> Result<()> {
    let (client, control) = connect(description_url).await?;
    // A TV that is already playing refuses a new address until stopped.
    let _ = soap(&client, &control, "Stop", "").await;
    let args = format!(
        "<CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
        escape(video_url),
        escape(&metadata(title, video_url, sub_url, mime))
    );
    soap(&client, &control, "SetAVTransportURI", &args).await?;
    soap(&client, &control, "Play", "<Speed>1</Speed>").await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn subtitles_reach_the_tv_as_utf8_with_a_mark() {
        assert_eq!(srt_for_tv("å".as_bytes()), "\u{feff}å".as_bytes());
        assert_eq!(srt_for_tv(&[0xE5]), "\u{feff}å".as_bytes());
        assert_eq!(srt_for_tv("\u{feff}å".as_bytes()), "\u{feff}å".as_bytes());
    }

    #[test]
    fn the_tv_clock_and_the_keyframe_to_start_on() {
        assert_eq!(clock_secs("1:10:40"), Some(4240.0));
        assert_eq!(clock_secs("NOT_IMPLEMENTED"), None);
        assert_eq!(
            last_at_or_before("4221.5\n4231.5,\n4241.5\n", 4235.0),
            Some(4231.5)
        );
        assert_eq!(last_at_or_before("", 10.0), None);
    }

    #[test]
    fn a_copy_is_made_only_when_the_first_track_is_wrong() {
        let tags = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(audio_to_keep(&tags("rus rus eng"), "en,eng"), Some(2));
        assert_eq!(audio_to_keep(&tags("eng rus"), "en,eng"), None);
        assert_eq!(audio_to_keep(&tags("rus"), "en,eng"), None);
    }

    #[tokio::test]
    async fn play_sets_the_address_then_plays_it() {
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let log = seen.clone();
        let app = axum::Router::new()
            .route(
                "/dmr",
                axum::routing::get(|| async {
                    "<root><service><serviceType>urn:schemas-upnp-org:service:AVTransport:1\
                     </serviceType><controlURL>/avt</controlURL></service></root>"
                }),
            )
            .route(
                "/avt",
                axum::routing::post(move |body: String| {
                    log.lock().unwrap().push(body);
                    async { "<ok/>" }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        play(
            &format!("http://{address}/dmr"),
            "A & B",
            "http://x/film.mkv?a=1&b=2",
            Some("http://x/s.srt"),
            "video/x-matroska",
        )
        .await
        .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].contains("<u:Stop "));
        assert!(seen[1].contains("<CurrentURI>http://x/film.mkv?a=1&amp;b=2</CurrentURI>"));
        assert!(seen[1].contains("s.srt"));
        assert!(seen[2].contains("<u:Play "));
    }
}
