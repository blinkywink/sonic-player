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
    /// The download's id ("" when it was started on slskd's own page).
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub cover: String,
    /// "starting", "waiting", "downloading", "adding", "done", "partial" or "failed"
    #[serde(default)]
    pub status: String,
    /// What to show under the title ("3 of 12 songs · 1.2 MB/s").
    #[serde(default)]
    pub detail: String,
    /// Has most of it, and the hub keeps searching for the rest by itself.
    #[serde(default)]
    pub looking: bool,
}

impl SlskDownload {
    pub fn finished(&self) -> bool {
        matches!(self.status.as_str(), "done" | "partial" | "failed")
    }

    /// The status for the download list, where "looking" can be stopped.
    pub fn shown_status(&self) -> &str {
        if self.looking { "looking" } else { &self.status }
    }

    /// Who it's by and how it's going, on one line.
    pub fn line(&self) -> String {
        let detail = if self.detail.is_empty() { format!("{:.0}%", self.percent) } else { self.detail.clone() };
        if self.artist.is_empty() || self.status == "downloading" { detail } else { format!("{} · {detail}", self.artist) }
    }
}

/// The music you already have, to mark it in search results.
#[derive(Default)]
pub struct Owned(std::collections::HashSet<(bool, String, String)>);

impl Owned {
    pub fn add(&mut self, song: bool, title: &str, artist: &str) {
        self.0.insert((song, plain(title), plain(artist)));
    }

    pub fn has(&self, item: &SlskResult) -> bool {
        // Album artists come with the year: "The Example Band (2013)".
        let artist = match item.artist.rsplit_once(" (") {
            Some((name, year)) if year.len() == 5 && year.ends_with(')') => name,
            _ => &item.artist,
        };
        self.0.contains(&(item.kind != "album", plain(&item.title), plain(artist)))
    }
}

/// Letters and digits only, so small differences in writing don't matter.
fn plain(text: &str) -> String {
    let text = text.trim().to_lowercase().replace('&', "and");
    let text = text.strip_suffix(" - ep").or_else(|| text.strip_suffix(" - single")).unwrap_or(&text);
    text.strip_prefix("the ").unwrap_or(text).chars().filter(|c| c.is_alphanumeric()).collect()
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

pub fn search(candidates: &[String], token: &str, query: &str) -> Result<Vec<SlskResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(70)
        .get(format!("{base}/slsk/search"))
        .query(&[("q", query), ("kind", "album")])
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

/// Starts downloading a search result. Returns the download's id ("" from an older server).
pub fn download(candidates: &[String], token: &str, item: &SlskResult) -> Result<String> {
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(20)
        .post(format!("{base}/slsk/download"))
        .header("X-Plex-Token", token)
        .json(&serde_json::json!({
            "username": item.username, "files": item.files, "title": item.title,
            "artist": item.artist, "cover": item.cover, "kind": item.kind,
        }))
        .send()
        .context("Couldn't send download to the jam server")?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp));
    }
    let reply: serde_json::Value = resp.json().unwrap_or_default();
    Ok(reply["id"].as_str().unwrap_or_default().to_owned())
}

/// "cancel" or "retry" one download, or "clear" the finished ones (with an empty id).
pub fn job_action(candidates: &[String], token: &str, id: &str, action: &str) -> Result<()> {
    let base = find_base(candidates)
        .context("Can't reach the jam server. Check the address in Settings.")?;
    let resp = client(15)
        .post(format!("{base}/slsk/job"))
        .header("X-Plex-Token", token)
        .json(&serde_json::json!({ "id": id, "action": action }))
        .send()
        .context("Couldn't reach the jam server")?;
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

/// A picture from the web. A slow or busy server gets two more chances.
pub fn fetch_image_bytes(url: &str) -> Option<Vec<u8>> {
    static HTTP: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let http = HTTP.get_or_init(|| client(12));
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(600 * attempt));
        }
        let answer = http.get(url).send();
        if let Ok(resp) = &answer
            && resp.status().is_client_error()
            && resp.status().as_u16() != 429
        {
            return None; // not there: asking again won't help
        }
        let Ok(resp) = answer.and_then(|resp| resp.error_for_status()) else { continue };
        if let Ok(bytes) = resp.bytes() {
            return (bytes.len() <= 8 * 1024 * 1024).then(|| bytes.to_vec());
        }
    }
    None
}

/// Loads search results' covers a few at a time, top ones first, and hands each to `done`.
pub fn load_covers(items: &[SlskResult], done: impl Fn(usize, Vec<u8>) + Send + Clone + 'static) {
    let waiting: std::collections::VecDeque<(usize, String)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !item.cover.is_empty())
        .map(|(index, item)| (index, item.cover.clone()))
        .collect();
    let waiting = std::sync::Arc::new(std::sync::Mutex::new(waiting));
    for _ in 0..6 {
        let (waiting, done) = (waiting.clone(), done.clone());
        std::thread::spawn(move || {
            loop {
                let next = waiting.lock().ok().and_then(|mut list| list.pop_front());
                let Some((index, url)) = next else { return };
                if let Some(bytes) = fetch_image_bytes(&url) {
                    done(index, bytes);
                }
            }
        });
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_music_is_recognised() {
        let mut owned = Owned::default();
        owned.add(false, "First Light", "The Example Band");
        owned.add(true, "Alpha & Beta", "Example Band");
        let item = |kind: &str, title: &str, artist: &str| SlskResult {
            kind: kind.into(), title: title.into(), artist: artist.into(), ..Default::default()
        };
        assert!(owned.has(&item("album", "First Light - EP", "Example Band (2013)")));
        assert!(owned.has(&item("track", "Alpha and Beta", "The Example Band")));
        assert!(!owned.has(&item("track", "First Light", "Example Band")));
        assert!(!owned.has(&item("album", "First Light (Deluxe)", "Example Band")));
        assert!(!owned.has(&item("album", "First Light", "Somebody Else")));
    }
}

/// Whether Plex has a newer cover than the saved file. The number that ends a cover's
/// address is when Plex last changed it.
pub fn cover_outdated(file: &std::path::Path, thumb: &str) -> bool {
    let changed: u64 = thumb.rsplit('/').next().and_then(|stamp| stamp.parse().ok()).unwrap_or(0);
    let saved = std::fs::metadata(file)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    saved.is_some_and(|saved| saved.as_secs() < changed)
}
