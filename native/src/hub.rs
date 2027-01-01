//! Talks to the jam relay (relay/relay.py) for Soulseek search/downloads and
//! high-res album cover lookups. Uses the same server address and Plex token as
//! listen-along so nothing extra needs to be configured.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SlskFile {
    pub filename: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SlskResult {
    /// "album" or "track"
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub quality_score: i32,
    pub username: String,
    #[serde(default)]
    pub track_count: usize,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub files: Vec<SlskFile>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SlskDownload {
    pub title: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub percent: f32,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub speed: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CoverCandidate {
    pub url: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub year: String,
    #[serde(default)]
    pub size: u32,
}

#[derive(Deserialize)]
struct SearchReply {
    #[serde(default)]
    results: Vec<SlskResult>,
}

#[derive(Deserialize)]
struct DownloadsReply {
    #[serde(default)]
    downloads: Vec<SlskDownload>,
}

#[derive(Deserialize)]
struct CoversReply {
    #[serde(default)]
    covers: Vec<CoverCandidate>,
}

fn client(timeout_secs: u64) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .unwrap_or_default()
}

fn find_base(candidates: &[String]) -> Option<String> {
    let http = client(4);
    for candidate in candidates {
        let ok = http
            .get(format!("{candidate}/jam/ping"))
            .timeout(Duration::from_secs(3))
            .send()
            .is_ok_and(|resp| resp.status().is_success());
        if ok {
            return Some(candidate.clone());
        }
    }
    None
}

fn error_text(resp: reqwest::blocking::Response) -> String {
    let status = resp.status();
    if let Ok(json) = resp.json::<serde_json::Value>()
        && let Some(msg) = json["error"].as_str()
    {
        return msg.to_owned();
    }
    format!("Server returned HTTP {}", status.as_u16())
}

pub fn search(candidates: &[String], token: &str, query: &str, kind: &str) -> Result<Vec<SlskResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(25)
        .get(format!("{base}/slsk/search"))
        .query(&[("q", query), ("kind", kind)])
        .header("X-Plex-Token", token)
        .send()
        .context("Couldn't search Soulseek through the jam server")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("The jam server needs to be updated to support Soulseek search.");
    }
    if !resp.status().is_success() {
        bail!("{}", error_text(resp));
    }
    let reply: SearchReply = resp.json().context("Invalid search reply from jam server")?;
    Ok(reply.results)
}

pub fn download(candidates: &[String], token: &str, username: &str, files: &[SlskFile]) -> Result<()> {
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(20)
        .post(format!("{base}/slsk/download"))
        .header("X-Plex-Token", token)
        .json(&serde_json::json!({ "username": username, "files": files }))
        .send()
        .context("Couldn't send download to the jam server")?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp));
    }
    Ok(())
}

pub fn downloads(candidates: &[String], token: &str) -> Result<Vec<SlskDownload>> {
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(10)
        .get(format!("{base}/slsk/downloads"))
        .header("X-Plex-Token", token)
        .send()
        .context("Couldn't check downloads on the jam server")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        bail!("{}", error_text(resp));
    }
    let reply: DownloadsReply = resp.json().context("Invalid downloads reply from jam server")?;
    Ok(reply.downloads)
}

/// Looks up high-res album covers through the jam server, falling back to iTunes
/// directly if the jam server isn't reachable or hasn't been updated yet.
pub fn search_covers(
    candidates: &[String],
    token: &str,
    artist: &str,
    album: &str,
) -> Result<Vec<CoverCandidate>> {
    if let Some(base) = find_base(candidates)
        && let Ok(resp) = client(10)
            .get(format!("{base}/covers/search"))
            .query(&[("artist", artist), ("album", album)])
            .header("X-Plex-Token", token)
            .send()
        && resp.status().is_success()
        && let Ok(reply) = resp.json::<CoversReply>()
        && !reply.covers.is_empty()
    {
        return Ok(reply.covers);
    }
    itunes_covers(artist, album)
}

fn itunes_covers(artist: &str, album: &str) -> Result<Vec<CoverCandidate>> {
    let term = format!("{artist} {album}").trim().to_owned();
    if term.is_empty() {
        return Ok(Vec::new());
    }
    let json: serde_json::Value = client(10)
        .get("https://itunes.apple.com/search")
        .query(&[("term", term.as_str()), ("media", "music"), ("entity", "album"), ("limit", "12")])
        .send()
        .context("Couldn't search for album covers")?
        .error_for_status()?
        .json()?;
    let mut covers = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in json["results"].as_array().into_iter().flatten() {
        let Some(raw) = item["artworkUrl100"].as_str() else { continue };
        let hi = rewrite_itunes_size(raw, 1200);
        if !seen.insert(hi.clone()) {
            continue;
        }
        covers.push(CoverCandidate {
            preview: rewrite_itunes_size(raw, 300),
            url: hi,
            title: item["collectionName"].as_str().unwrap_or_default().to_owned(),
            artist: item["artistName"].as_str().unwrap_or_default().to_owned(),
            year: item["releaseDate"].as_str().unwrap_or_default().chars().take(4).collect(),
            size: 1200,
        });
    }
    Ok(covers)
}

fn rewrite_itunes_size(url: &str, size: u32) -> String {
    if let Some((prefix, _)) = url.rsplit_once('/') {
        format!("{prefix}/{size}x{size}bb.jpg")
    } else {
        url.to_owned()
    }
}

pub fn fetch_image_bytes(url: &str) -> Option<Vec<u8>> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let resp = client(10).get(url).send().ok()?.error_for_status().ok()?;
    let bytes = resp.bytes().ok()?;
    if bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    Some(bytes.to_vec())
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}
