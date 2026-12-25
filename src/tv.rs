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

/// When `source` needs it, write a copy into `dir` holding only the wanted
/// sound (no re-encoding) and return its path. A source still downloading makes
/// this take as long as the download.
pub async fn copy_with_audio(source: &str, wanted: &str, dir: &Path) -> Result<Option<PathBuf>> {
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
    let Some(track) = audio_to_keep(&languages, wanted) else {
        return Ok(None);
    };
    // Earlier copies go; one the TV is still reading stays until next time.
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("tv-copy-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let stamp = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
    let copy = dir.join(format!("tv-copy-{stamp}.mkv"));
    let status = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i", source, "-map", "0:v:0", "-map"])
        .arg(format!("0:a:{track}"))
        .args(["-c", "copy", "-map_metadata", "-1"])
        .arg(&copy)
        .kill_on_drop(true)
        .status()
        .await
        .context("ffmpeg did not run")?;
    anyhow::ensure!(
        status.success(),
        "could not make a copy with the right sound"
    );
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
