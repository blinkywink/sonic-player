use anyhow::{Context, Result, bail};
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, RwLock, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Plex {
    pub http: Client,
    account: Account,
    /// The address in use; shared by every clone so a reconnect helps them all.
    endpoint: Arc<RwLock<Endpoint>>,
    /// Held while looking for a working address, so only one search runs at a time.
    reconnecting: Arc<Mutex<Option<Instant>>>,
    token: String,
    pub library: String,
    /// Every music library on the server as (key, title), in server order.
    pub sections: Vec<(String, String)>,
    pub server_id: String,
}

#[derive(Clone)]
struct Endpoint {
    url: Url,
    local: bool,
}

/// A music library server found at one of its addresses.
struct Found {
    endpoint: Endpoint,
    token: String,
    server_id: String,
    music: Vec<Section>,
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub rating_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<std::path::PathBuf>,
    pub title: String,
    #[serde(default)]
    pub parent_title: String,
    #[serde(default)]
    pub parent_rating_key: String,
    #[serde(default)]
    pub grandparent_title: String,
    /// The song's own artist, when it differs from the album artist (songs on a
    /// compilation, featured artists).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_title: String,
    #[serde(default)]
    pub thumb: String,
    #[serde(default)]
    pub parent_thumb: String,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub year: u32,
    /// When it was added to the library (Unix seconds).
    #[serde(default)]
    pub added_at: u64,
    #[serde(default)]
    pub index: u32,
    #[serde(default, rename = "parentIndex")]
    pub disc: u32,
    #[serde(default, rename = "Media")]
    pub(crate) media: Vec<Media>,
}

impl Entry {
    /// Who performs the song: its own artist if it has one (a song on a "Various
    /// Artists" compilation), otherwise the album's.
    pub fn artist(&self) -> &str {
        if self.original_title.is_empty() {
            &self.grandparent_title
        } else {
            &self.original_title
        }
    }

    pub fn local(local_path: std::path::PathBuf) -> Option<Self> {
        Some(Self {
            rating_key: format!("local:{}", local_path.display()),
            title: local_path.file_stem()?.to_string_lossy().into_owned(),
            local_path: Some(local_path),
            ..Self::default()
        })
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(crate) struct Media {
    #[serde(default, rename = "Part")]
    parts: Vec<Part>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Part {
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pin {
    id: u64,
    code: String,
    auth_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    client_identifier: String,
    provides: String,
    access_token: Option<String>,
    /// The server's public IP as plex.tv last saw it.
    #[serde(default)]
    public_address: String,
    #[serde(default)]
    connections: Vec<Connection>,
}

/// Loudness measured ahead of time (by the Plex server's loudness analysis, or
/// ReplayGain tags in local files): gains in dB, peaks as linear sample values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Loudness {
    pub track_gain: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain: Option<f32>,
    pub album_peak: Option<f32>,
}

impl Loudness {
    /// The volume to play at: album values when playing an album in order, track
    /// values otherwise (each falls back to the other), lowered if needed so the
    /// peak can't clip. 1.0 when nothing was measured.
    pub fn gain(&self, album: bool) -> f32 {
        let (gain, peak) = if album {
            (self.album_gain.or(self.track_gain), self.album_peak.or(self.track_peak))
        } else {
            (self.track_gain.or(self.album_gain), self.track_peak.or(self.album_peak))
        };
        let Some(gain) = gain else { return 1.0 };
        let mut linear = 10f32.powf(gain.clamp(-24.0, 12.0) / 20.0);
        if let Some(peak) = peak.filter(|peak| *peak > 0.0) {
            linear = linear.min(0.98 / peak);
        }
        linear
    }

    /// What leveling does with this song, e.g. "album gain −10.7 dB".
    pub fn describe(&self, album: bool) -> String {
        let album = album && self.album_gain.is_some();
        let db = 20.0 * self.gain(album).log10();
        let kind = if album { "album" } else { "track" };
        format!("{kind} gain {}{:.1} dB", if db < 0.0 { "−" } else { "+" }, db.abs())
    }

    fn found(self) -> Option<Self> {
        (self.track_gain.is_some() || self.album_gain.is_some()).then_some(self)
    }
}

/// Whether the song at `index` plays as part of its album (Plexamp's "smart" choice):
/// album gain when the song next to it in the queue is from the same album, so
/// tracks that run into each other keep their mastered balance; track gain when it
/// sits between songs from other albums (shuffle, mixed queues).
pub fn album_neighbors(queue: &[Entry], index: usize) -> bool {
    let Some(track) = queue.get(index) else { return false };
    let same = |other: Option<&Entry>| other.is_some_and(|o| o.parent_rating_key == track.parent_rating_key);
    same(index.checked_sub(1).and_then(|i| queue.get(i))) || same(queue.get(index + 1))
}

/// A gain like "-7.84", "-7.84 dB" or a JSON number.
pub(crate) fn parse_gain(text: &str) -> Option<f32> {
    text.split_whitespace().next()?.trim_end_matches("dB").parse().ok()
}

/// Loudness by track key, for every analyzed track seen so far (saved between runs).
static LOUDNESS: LazyLock<Mutex<HashMap<String, Loudness>>> = LazyLock::new(Default::default);

/// Loads loudness saved by an earlier run.
pub fn restore_loudness(path: &std::path::Path) {
    let Some(saved) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<HashMap<String, Loudness>>(&bytes).ok())
    else {
        return;
    };
    if let Ok(mut cache) = LOUDNESS.lock() {
        cache.extend(saved);
    }
}

/// Forgets all known loudness (another server's songs have other numbers).
#[allow(dead_code)] // Used by the desktop app; the phone shares this file.
pub fn forget_loudness() {
    if let Ok(mut cache) = LOUDNESS.lock() {
        cache.clear();
    }
}

/// Saves every known track's loudness for the next run.
pub fn save_loudness(path: &std::path::Path) {
    let bytes = LOUDNESS.lock().ok().and_then(|cache| serde_json::to_vec(&*cache).ok());
    if let Some(bytes) = bytes {
        let _ = crate::cache::write_atomic(path, &bytes);
    }
}

/// A track's loudness from its full metadata (an item of /library/metadata/...).
fn parse_loudness(item: &serde_json::Value) -> Option<Loudness> {
    let number = |value: &serde_json::Value| {
        value.as_f64().map(|n| n as f32).or_else(|| parse_gain(value.as_str()?))
    };
    item["Media"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|media| media["Part"].as_array().into_iter().flatten())
        .flat_map(|part| part["Stream"].as_array().into_iter().flatten())
        .filter(|stream| stream["streamType"].as_i64() == Some(2))
        .find_map(|stream| {
            Loudness {
                track_gain: number(&stream["gain"]),
                track_peak: number(&stream["peak"]),
                album_gain: number(&stream["albumGain"]),
                album_peak: number(&stream["albumPeak"]),
            }
            .found()
        })
}

/// The volume to play a song at. One that hasn't been measured yet (a new download)
/// gets the library's usual gain: unchanged, it'd be far louder than everything else.
pub fn level(loudness: Option<Loudness>, album: bool) -> f32 {
    loudness.map_or_else(|| 10f32.powf(usual_gain() / 20.0), |loudness| loudness.gain(album))
}

/// The middle gain (dB, never a boost) of all measured songs.
fn usual_gain() -> f32 {
    let gains = LOUDNESS
        .lock()
        .map(|cache| cache.values().filter_map(|l| l.track_gain.or(l.album_gain)).collect())
        .unwrap_or_default();
    middle_gain(gains)
}

fn middle_gain(mut gains: Vec<f32>) -> f32 {
    gains.retain(|gain| gain.is_finite());
    if gains.len() < 20 {
        return -9.0; // too few to tell: about right for modern music
    }
    gains.sort_by(f32::total_cmp);
    gains[gains.len() / 2].clamp(-15.0, 0.0)
}

/// The settings line for a song's leveling.
pub fn leveling_note(loudness: Option<Loudness>, album: bool) -> String {
    match loudness {
        Some(loudness) => format!("Now playing: {}", loudness.describe(album)),
        None => format!(
            "Now playing: not measured yet, so it plays at your library's usual level (−{:.1} dB)",
            -usual_gain()
        ),
    }
}

/// An address typed in Settings (e.g. "203.0.113.7:25565"), tried right after the
/// home network.
static MANUAL_ADDRESS: RwLock<Option<Url>> = RwLock::new(None);

/// Sets (or clears, with "") the address typed in Settings. Accepts "host:port",
/// or a full http(s):// URL.
pub fn set_manual_address(text: &str) -> Result<()> {
    let text = text.trim().trim_end_matches('/');
    let url = if text.is_empty() {
        None
    } else {
        let full = if text.contains("://") { text.to_owned() } else { format!("http://{text}") };
        let url = Url::parse(&full).context("Enter an address like 203.0.113.7:25565")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            bail!("Enter an address like 203.0.113.7:25565");
        }
        Some(url)
    };
    if let Ok(mut manual) = MANUAL_ADDRESS.write() {
        *manual = url;
    }
    Ok(())
}

/// Short reason a connection attempt failed, for the "couldn't reach" message.
fn describe_failure(error: &anyhow::Error) -> String {
    match error.downcast_ref::<reqwest::Error>() {
        Some(e) if e.is_timeout() => "timed out".into(),
        Some(e) if e.is_connect() => "couldn't connect".into(),
        Some(e) if e.status().is_some() => format!("HTTP {}", e.status().map(|s| s.as_u16()).unwrap_or(0)),
        Some(e) if e.is_decode() => "not a Plex server".into(),
        Some(_) => "failed".into(),
        None => error.to_string(),
    }
}

#[derive(Deserialize)]
struct Connection {
    uri: Url,
    local: bool,
    relay: bool,
}

#[derive(Deserialize)]
struct Envelope<T> {
    #[serde(rename = "MediaContainer")]
    container: T,
}

#[derive(Deserialize)]
struct Sections {
    #[serde(default, rename = "Directory")]
    directories: Vec<Section>,
}

#[derive(Deserialize)]
struct Section {
    key: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "type")]
    kind: String,
    /// When the library's content last changed (to skip reloading unchanged ones).
    #[serde(default, rename = "contentChangedAt")]
    changed_at: u64,
    #[serde(default, rename = "updatedAt")]
    updated_at: u64,
}

#[derive(Deserialize)]
struct Items {
    #[serde(default, rename = "Metadata")]
    entries: Vec<Entry>,
}

fn headers(request: RequestBuilder, id: &str) -> RequestBuilder {
    request
        .header("Accept", "application/json")
        .header("X-Plex-Product", "Sonic")
        .header("X-Plex-Client-Identifier", id)
}

#[derive(Clone, Deserialize, Serialize)]
struct Account {
    token: String,
    client_id: String,
    /// The server address that worked last, tried first next time (no plex.tv
    /// round trip, so the library is up sooner).
    #[serde(default)]
    server: Option<SavedServer>,
}

#[derive(Clone, Deserialize, Serialize)]
struct SavedServer {
    url: Url,
    local: bool,
    token: String,
    server_id: String,
}

/// Checks one server address: its music libraries, if it answers in time.
fn probe(
    http: &Client,
    client_id: &str,
    url: Url,
    local: bool,
    token: String,
    server_id: String,
    timeout: Duration,
) -> Result<Found> {
    let sections = headers(http.get(url.join("/library/sections")?), client_id)
        .header("X-Plex-Token", &token)
        .timeout(timeout)
        .send()?
        .error_for_status()?
        .json::<Envelope<Sections>>()?;
    let music: Vec<Section> = sections
        .container
        .directories
        .into_iter()
        .filter(|s| matches!(s.kind.as_str(), "artist" | "music"))
        .collect();
    if music.is_empty() {
        bail!("no music library");
    }
    Ok(Found { endpoint: Endpoint { url, local }, token, server_id, music })
}

const KEYRING_ACCOUNT: &str = "Plex";

fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

const NO_SERVER: &str = "No Plex server was found on this account";

impl Plex {
    pub fn restore() -> Result<Option<Self>> {
        let Some(account) = crate::credentials::read::<Account>(KEYRING_ACCOUNT)? else {
            return Ok(None);
        };
        let http = http_client()?;
        // The address that worked last time usually still does: use it straight away.
        if let Some(saved) = account.server.clone()
            && let Ok(found) = probe(
                &http,
                &account.client_id,
                saved.url,
                saved.local,
                saved.token,
                saved.server_id,
                Duration::from_secs(3),
            )
        {
            return Ok(Some(Self::from_found(http, account, found, None)?));
        }
        // Look for the same server at another address, not just any server on the
        // account (a friend's shared one would show their library instead). Only
        // if it's gone from the account entirely, take another one.
        if let Some(saved) = &account.server {
            match Self::find_server(&http, &account, Some(&saved.server_id)) {
                Ok(found) => {
                    let plex = Self::from_found(http, account, found, None)?;
                    plex.remember();
                    return Ok(Some(plex));
                }
                Err(error) if !error.to_string().starts_with(NO_SERVER) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(Some(Self::discover(http, account, None)?))
    }

    /// Saves the working address for next launch (in the background).
    fn remember(&self) {
        let mut account = self.account.clone();
        account.server = Some(SavedServer {
            url: self.server(),
            local: self.is_local(),
            token: self.token.clone(),
            server_id: self.server_id.clone(),
        });
        thread::spawn(move || {
            let _ = crate::credentials::save(KEYRING_ACCOUNT, &account);
        });
    }

    /// Asks the server for a tiny reply. Keeps the connection warm while playing
    /// and notices a dead address early (then finds a new one).
    pub fn ping(&self) -> bool {
        let alive = self
            .request("/identity")
            .and_then(|request| Ok(request.timeout(Duration::from_secs(5)).send()?.error_for_status()?))
            .is_ok();
        alive || self.reconnect()
    }

    /// A fingerprint of when the chosen libraries last changed; the same value
    /// means the saved album list is still current.
    pub fn library_stamp(&self, wanted: &[String]) -> Option<String> {
        let sections = self
            .send("/library/sections", |request| request.timeout(Duration::from_secs(5)))
            .ok()?
            .json::<Envelope<Sections>>()
            .ok()?;
        let chosen = self.chosen_sections(wanted);
        let mut stamp: Vec<String> = sections
            .container
            .directories
            .iter()
            .filter(|section| chosen.is_empty() || chosen.contains(&section.key))
            .map(|section| format!("{}:{}:{}", section.key, section.changed_at, section.updated_at))
            .collect();
        stamp.sort();
        // A new cover doesn't always change the library's own dates.
        for section in if chosen.is_empty() { vec![self.library.clone()] } else { chosen } {
            let newest = self
                .send(&format!("/library/sections/{section}/all"), |request| {
                    request.timeout(Duration::from_secs(5)).query(&[
                        ("type", "9"),
                        ("sort", "updatedAt:desc"),
                        ("X-Plex-Container-Start", "0"),
                        ("X-Plex-Container-Size", "1"),
                    ])
                })
                .ok()?
                .json::<Envelope<Items>>()
                .ok()?;
            stamp.extend(newest.container.entries.first().map(|album| format!("{}:{}", album.rating_key, album.thumb)));
        }
        Some(format!("{}|{}", self.server_id, stamp.join(",")))
    }

    pub fn forget() -> Result<()> {
        crate::credentials::remove(KEYRING_ACCOUNT)
    }

    pub fn sign_in() -> Result<Self> {
        let http = http_client()?;
        let client_id = uuid::Uuid::new_v4().to_string();
        let pin: Pin = headers(
            http.post("https://plex.tv/api/v2/pins?strong=true"),
            &client_id,
        )
        .send()?
        .error_for_status()?
        .json()?;
        let mut auth = Url::parse("https://app.plex.tv/auth/")?;
        let query = url_query(&client_id, &pin.code);
        auth.set_fragment(Some(&format!("!?{query}")));
        // On iPhone the `open` crate needs a jailbreak tool; use UIKit instead.
        #[cfg(target_os = "ios")]
        crate::ios::open_url(auth.as_str());
        #[cfg(not(target_os = "ios"))]
        open::that_detached(auth.as_str()).context("Opening Plex sign-in")?;
        let deadline = Instant::now() + Duration::from_secs(180);
        let account_token = loop {
            if Instant::now() >= deadline {
                bail!("Plex sign-in timed out");
            }
            thread::sleep(Duration::from_secs(2));
            let status: Pin = headers(
                http.get(format!("https://plex.tv/api/v2/pins/{}", pin.id)),
                &client_id,
            )
            .send()?
            .error_for_status()?
            .json()?;
            if let Some(token) = status.auth_token {
                break token;
            }
        };
        let account = Account {
            token: account_token,
            client_id,
            server: None,
        };
        let _ = crate::credentials::save(KEYRING_ACCOUNT, &account);
        Self::discover(http, account, None)
    }

    /// The Plex account's sign-in token (the jam relay checks it with plex.tv to
    /// keep jams to one account).
    pub fn account_token(&self) -> String {
        self.account.token.clone()
    }

    /// The server address in use, and whether it is on the home network.
    pub fn server(&self) -> Url {
        self.endpoint.read().map(|e| e.url.clone()).unwrap_or_else(|e| e.into_inner().url.clone())
    }

    pub fn is_local(&self) -> bool {
        self.endpoint.read().map(|e| e.local).unwrap_or(false)
    }

    /// Looks for a working address for the same server again (after a network
    /// change, such as leaving home). Returns whether one was found.
    pub fn reconnect(&self) -> bool {
        let Ok(mut last) = self.reconnecting.lock() else { return false };
        // Someone else just reconnected; use what they found.
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
            return true;
        }
        let found = Self::find_server(&self.http, &self.account, Some(&self.server_id));
        *last = Some(Instant::now());
        match found {
            Ok(found) => {
                if let Ok(mut endpoint) = self.endpoint.write() {
                    *endpoint = found.endpoint;
                }
                self.remember();
                true
            }
            Err(_) => false,
        }
    }

    /// Finds the best working address for this server now (Settings' refresh button).
    pub fn refresh_connection(&self) -> Result<Self> {
        let found = Self::find_server(&self.http, &self.account, Some(&self.server_id))?;
        if let Ok(mut endpoint) = self.endpoint.write() {
            *endpoint = found.endpoint;
        }
        if let Ok(mut last) = self.reconnecting.lock() {
            *last = Some(Instant::now());
        }
        Ok(self.clone())
    }

    fn discover(http: Client, account: Account, current: Option<(&str, &str)>) -> Result<Self> {
        let found = Self::find_server(&http, &account, current.map(|(server, _)| server))?;
        let plex = Self::from_found(http, account, found, current.map(|(_, library)| library))?;
        plex.remember();
        Ok(plex)
    }

    fn from_found(http: Client, account: Account, found: Found, library: Option<&str>) -> Result<Self> {
        let section = found
            .music
            .iter()
            .find(|s| library.is_none_or(|library| s.key == library))
            .or(found.music.first())
            .context("No Plex music library was found")?;
        Ok(Self {
            http,
            account,
            endpoint: Arc::new(RwLock::new(found.endpoint)),
            reconnecting: Arc::new(Mutex::new(None)),
            token: found.token,
            library: section.key.clone(),
            sections: found.music.into_iter().map(|s| (s.key, s.title)).collect(),
            server_id: found.server_id,
        })
    }

    /// Tries every address of every music server at once and returns the best one
    /// that answers: home network, an address typed in Settings, direct remote
    /// (HTTPS, then HTTP), the server's public IP on its known ports, then Plex's
    /// relay as a last resort.
    fn find_server(http: &Client, account: &Account, only: Option<&str>) -> Result<Found> {
        let devices: Vec<Device> = headers(
            http.get("https://plex.tv/api/v2/resources?includeHttps=1&includeRelay=1"),
            &account.client_id,
        )
        .header("X-Plex-Token", &account.token)
        .send()
        .context("Couldn't reach plex.tv. Check your internet connection")?
        .error_for_status()?
        .json()?;
        let manual = MANUAL_ADDRESS.read().ok().and_then(|manual| manual.clone());
        // (rank, url, local, token, server id); lower rank is better.
        let mut candidates: Vec<(u8, Url, bool, String, String)> = Vec::new();
        for device in devices
            .into_iter()
            .filter(|device| device.provides.split(',').any(|p| p == "server"))
            .filter(|device| only.is_none_or(|id| device.client_identifier == id))
        {
            let token = device.access_token.clone().unwrap_or_else(|| account.token.clone());
            let id = device.client_identifier.clone();
            let mut ports = vec![32400];
            for connection in &device.connections {
                if !matches!(connection.uri.scheme(), "http" | "https") {
                    continue;
                }
                let https = connection.uri.scheme() == "https";
                let rank = match (connection.local, connection.relay, https) {
                    (true, _, true) => 0,
                    (true, _, false) => 1,
                    (false, true, _) => 6,
                    (false, false, true) => 3,
                    (false, false, false) => 4,
                };
                if !connection.local
                    && !connection.relay
                    && let Some(port) = connection.uri.port_or_known_default()
                    && !ports.contains(&port)
                {
                    ports.push(port);
                }
                candidates.push((rank, connection.uri.clone(), connection.local, token.clone(), id.clone()));
            }
            if let Some(url) = &manual {
                candidates.push((2, url.clone(), false, token.clone(), id.clone()));
            }
            // plex.tv's remote addresses can carry the wrong port (for example when
            // the router forwards a custom one); try the public IP directly too.
            if !device.public_address.is_empty() {
                for port in ports {
                    if let Ok(url) = Url::parse(&format!("http://{}:{port}", device.public_address))
                        && !candidates.iter().any(|(_, known, ..)| *known == url)
                    {
                        candidates.push((5, url, false, token.clone(), id.clone()));
                    }
                }
            }
        }
        candidates.sort_by_key(|(rank, ..)| *rank);
        if candidates.is_empty() {
            bail!("{NO_SERVER}");
        }

        let labels: Vec<String> = candidates
            .iter()
            .map(|(rank, url, ..)| {
                let host = url.host_str().unwrap_or("?");
                let port = url.port_or_known_default().unwrap_or(0);
                if *rank == 6 { "Plex relay".to_owned() } else { format!("{host}:{port}") }
            })
            .collect();
        let (tx, rx) = mpsc::channel();
        for (index, (_, url, local, token, server_id)) in candidates.into_iter().enumerate() {
            let (tx, http, client_id) = (tx.clone(), http.clone(), account.client_id.clone());
            thread::spawn(move || {
                let result = probe(&http, &client_id, url, local, token, server_id, Duration::from_secs(6));
                let _ = tx.send((index, result.map_err(|error| describe_failure(&error))));
            });
        }
        drop(tx);

        // Take the best-ranked address that answered, once every better one has failed.
        let mut results: Vec<Option<std::result::Result<Found, String>>> = Vec::new();
        results.resize_with(labels.len(), || None);
        while let Ok((index, result)) = rx.recv() {
            results[index] = Some(result);
            for slot in &mut results {
                match slot {
                    Some(Ok(_)) => {
                        if let Some(Ok(found)) = slot.take() {
                            return Ok(found);
                        }
                    }
                    Some(Err(_)) => continue,
                    None => break,
                }
            }
        }
        let tried: Vec<String> = labels
            .iter()
            .zip(&results)
            .map(|(label, result)| match result {
                Some(Err(reason)) => format!("{label} {reason}"),
                _ => format!("{label} no answer"),
            })
            .collect();
        bail!(
            "Couldn't reach your Plex server ({}). Away from home? Turn on Remote Access in Plex, or enter your public address in Settings.",
            tried.join(", ")
        )
    }

    /// Sends a request, and if the server can't be reached, finds a working address
    /// (e.g. after leaving home) and tries once more.
    fn send(&self, path: &str, build: impl Fn(RequestBuilder) -> RequestBuilder) -> Result<reqwest::blocking::Response> {
        match build(self.request(path)?).send() {
            Ok(response) => Ok(response.error_for_status()?),
            Err(error) if (error.is_connect() || error.is_timeout()) && self.reconnect() => {
                Ok(build(self.request(path)?).send()?.error_for_status()?)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn request(&self, path: &str) -> Result<RequestBuilder> {
        let server = self.server();
        let url = server.join(path)?;
        if url.origin() != server.origin() {
            bail!("Unexpected Plex resource origin");
        }
        Ok(
            headers(self.http.get(url), &self.account.client_id)
                .header("X-Plex-Token", &self.token),
        )
    }

    /// Library keys to load: the wanted ones that still exist, or every music library
    /// when nothing is chosen (or none of the chosen ones are left).
    pub fn chosen_sections(&self, wanted: &[String]) -> Vec<String> {
        let keys: Vec<String> = self
            .sections
            .iter()
            .map(|(key, _)| key.clone())
            .filter(|key| wanted.contains(key))
            .collect();
        if keys.is_empty() {
            self.sections.iter().map(|(key, _)| key.clone()).collect()
        } else {
            keys
        }
    }

    /// Albums from the chosen music libraries, without duplicates.
    pub fn albums(&self, wanted: &[String]) -> Result<Vec<Entry>> {
        let mut seen = std::collections::HashSet::new();
        let mut all = Vec::new();
        let sections = self.chosen_sections(wanted);
        let sections = if sections.is_empty() {
            vec![self.library.clone()]
        } else {
            sections
        };
        for section in sections {
            for album in self.section_albums(&section)? {
                if seen.insert(album.rating_key.clone()) {
                    all.push(album);
                }
            }
        }
        Ok(all)
    }

    fn section_albums(&self, section: &str) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        loop {
            let start = entries.len().to_string();
            let page = self
                .send(&format!("/library/sections/{section}/all"), |request| {
                    request.query(&[
                        ("type", "9"),
                        ("sort", "titleSort"),
                        ("X-Plex-Container-Start", &start),
                        ("X-Plex-Container-Size", "200"),
                    ])
                })?
                .json::<Envelope<Items>>()?
                .container
                .entries;
            let done = page.len() < 200
                || entries.last().is_some_and(|last: &Entry| {
                    page.iter().any(|entry| entry.rating_key == last.rating_key)
                });
            if entries
                .last()
                .is_some_and(|last| page.iter().any(|entry| entry.rating_key == last.rating_key))
            {
                break;
            }
            entries.extend(page);
            if done {
                break;
            }
        }
        Ok(entries)
    }

    pub fn tracks(&self, album: &Entry) -> Result<Vec<Entry>> {
        Ok(self
            .send(&format!("/library/metadata/{}/children", album.rating_key), |request| request)?
            .json::<Envelope<Items>>()?
            .container
            .entries)
    }

    /// The track's loudness: saved values first; only a track Plex hadn't analyzed
    /// when the library was last loaded is asked about (and saved once found).
    pub fn loudness(&self, track: &Entry) -> Option<Loudness> {
        if let Some(known) = LOUDNESS.lock().ok().and_then(|cache| cache.get(&track.rating_key).copied()) {
            return Some(known);
        }
        let value: serde_json::Value = self
            .send(&format!("/library/metadata/{}", track.rating_key), |request| {
                request.query(&[("includeLoudnessRamps", "1")]).timeout(Duration::from_secs(5))
            })
            .ok()?
            .json()
            .ok()?;
        let loudness = parse_loudness(&value["MediaContainer"]["Metadata"][0])?;
        if let Ok(mut cache) = LOUDNESS.lock() {
            cache.insert(track.rating_key.clone(), loudness);
        }
        Some(loudness)
    }

    /// Every track in the chosen libraries in a few large pages, grouped by album key
    /// and in album order. Stops after `limit` tracks (the rest load per album).
    pub fn all_tracks(&self, wanted: &[String], limit: usize) -> Result<HashMap<String, Vec<Entry>>> {
        let mut sections = self.chosen_sections(wanted);
        if sections.is_empty() {
            sections.push(self.library.clone());
        }
        let mut albums: HashMap<String, Vec<Entry>> = HashMap::new();
        let mut count = 0usize;
        'sections: for section in sections {
            let mut start = 0usize;
            loop {
                let first = start.to_string();
                let page = self
                    .send(&format!("/library/sections/{section}/all"), |request| {
                        request
                            .query(&[
                                ("type", "10"),
                                ("X-Plex-Container-Start", first.as_str()),
                                ("X-Plex-Container-Size", "1000"),
                            ])
                            .timeout(Duration::from_secs(60))
                    })?
                    .json::<Envelope<Items>>()?
                    .container
                    .entries;
                let size = page.len();
                for track in page {
                    if !track.parent_rating_key.is_empty() {
                        albums.entry(track.parent_rating_key.clone()).or_default().push(track);
                        count += 1;
                    }
                }
                start += size;
                if size < 1000 {
                    break;
                }
                if count >= limit {
                    break 'sections;
                }
            }
        }
        for tracks in albums.values_mut() {
            tracks.sort_by_key(|track| (track.disc, track.index));
        }
        Ok(albums)
    }

    /// Loads loudness for these tracks in batched requests: all of them (`all`), or
    /// only those not known yet. Returns how many were found.
    pub fn load_loudness(&self, mut keys: Vec<String>, all: bool) -> Result<usize> {
        if !all && let Ok(cache) = LOUDNESS.lock() {
            keys.retain(|key| !cache.contains_key(key));
        }
        let mut found = 0;
        for batch in keys.chunks(100) {
            let value: serde_json::Value = self
                .send(&format!("/library/metadata/{}", batch.join(",")), |request| {
                    request.query(&[("includeLoudnessRamps", "1")]).timeout(Duration::from_secs(30))
                })?
                .json()?;
            let items = value["MediaContainer"]["Metadata"].as_array().cloned().unwrap_or_default();
            let Ok(mut cache) = LOUDNESS.lock() else { break };
            for item in &items {
                if let (Some(key), Some(loudness)) = (item["ratingKey"].as_str(), parse_loudness(item)) {
                    cache.insert(key.to_owned(), loudness);
                    found += 1;
                }
            }
        }
        Ok(found)
    }

    /// Background library sync after the album list loads: album tracks, then their
    /// loudness. Loads only what isn't known yet, unless `all` (a manual refresh).
    /// `known` holds the album tracks already saved; new tracks are passed to
    /// `loaded` as soon as they're in, before loudness is fetched.
    pub fn sync(
        &self,
        wanted: &[String],
        albums: &[Entry],
        known: &HashMap<String, Vec<Entry>>,
        all: bool,
        loaded: impl FnOnce(HashMap<String, Vec<Entry>>),
    ) -> Result<()> {
        const TRACK_LIMIT: usize = 100_000;
        let missing: Vec<&Entry> = albums
            .iter()
            .filter(|album| album.local_path.is_none() && !known.contains_key(&album.rating_key))
            .collect();
        let tracks = if all || known.is_empty() || missing.len() > 40 {
            self.all_tracks(wanted, TRACK_LIMIT)?
        } else {
            let mut tracks = HashMap::new();
            for album in missing {
                if let Ok(list) = self.tracks(album) {
                    tracks.insert(album.rating_key.clone(), list);
                }
            }
            tracks
        };
        let keys: Vec<String> = tracks
            .values()
            .chain(if all { None } else { Some(known.values()) }.into_iter().flatten())
            .flatten()
            .filter(|track| track.local_path.is_none())
            .map(|track| track.rating_key.clone())
            .collect();
        loaded(tracks);
        self.load_loudness(keys, all)?;
        Ok(())
    }

    /// The song's audio from a byte offset onward (to resume or jump a download).
    pub fn track_audio_from(&self, track: &Entry, offset: u64) -> Result<reqwest::blocking::Response> {
        let part = track
            .media
            .iter()
            .find_map(|m| m.parts.first())
            .context("Plex gave this track no playable file")?;
        let range = format!("bytes={offset}-");
        let response =
            self.send(&part.key, |request| request.timeout(Duration::from_secs(120)).header("Range", range.as_str()))?;
        // A server that ignores the range sends the song from the start; saved at
        // `offset`, that would be the wrong audio.
        if offset > 0 && response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            bail!("The server can't resume this song");
        }
        Ok(response)
    }

    pub fn track_audio(&self, track: &Entry) -> Result<reqwest::blocking::Response> {
        let part = track
            .media
            .iter()
            .find_map(|m| m.parts.first())
            .context("Plex gave this track no playable file")?;
        self.send(&part.key, |request| request.timeout(Duration::from_secs(120)))
    }

    /// Permanently deletes an album or track from Plex (requires "Allow media deletion"
    /// and a writable music folder on the Plex server).
    pub fn delete_item(&self, rating_key: &str) -> Result<()> {
        let server = self.server();
        let url = server.join(&format!("/library/metadata/{rating_key}"))?;
        if url.origin() != server.origin() {
            bail!("Unexpected Plex resource origin");
        }
        let response = headers(self.http.delete(url), &self.account.client_id)
            .header("X-Plex-Token", &self.token)
            .timeout(Duration::from_secs(15))
            .send()
            .context("Couldn't reach Plex to delete this item")?;
        if response.status() == reqwest::StatusCode::BAD_REQUEST
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            bail!("Plex refused to delete this. Make sure 'Allow media deletion' is enabled in Plex Settings → Library and the folder is writable.");
        }
        response.error_for_status()?;
        Ok(())
    }

    /// Uploads a new high-res album cover to Plex by downloading `cover_url` and
    /// sending the raw bytes (falling back to Plex's URL parameter if needed).
    pub fn set_poster(&self, rating_key: &str, cover_url: &str) -> Result<Vec<u8>> {
        let bytes = self
            .http
            .get(cover_url)
            .timeout(Duration::from_secs(15))
            .send()
            .context("Couldn't download the new cover")?
            .error_for_status()?
            .bytes()
            .context("Couldn't read the new cover")?
            .to_vec();
        let server = self.server();
        let url = server.join(&format!("/library/metadata/{rating_key}/posters"))?;
        if url.origin() != server.origin() {
            bail!("Unexpected Plex resource origin");
        }
        let uploaded = headers(self.http.post(url.clone()), &self.account.client_id)
            .header("X-Plex-Token", &self.token)
            .header("Content-Type", "image/jpeg")
            .body(bytes.clone())
            .timeout(Duration::from_secs(20))
            .send();
        match uploaded {
            Ok(resp) if resp.status().is_success() => return Ok(bytes),
            _ => {
                // Fallback: let Plex fetch the URL directly.
                headers(self.http.post(url), &self.account.client_id)
                    .header("X-Plex-Token", &self.token)
                    .query(&[("url", cover_url)])
                    .timeout(Duration::from_secs(20))
                    .send()
                    .context("Couldn't update the cover on Plex")?
                    .error_for_status()
                    .context("Plex rejected the new cover")?;
                Ok(bytes)
            }
        }
    }

    /// Asks Plex to scan the chosen music libraries (for example after a download finishes).
    pub fn refresh_sections(&self, wanted: &[String]) {
        let sections = self.chosen_sections(wanted);
        for section in sections {
            if let Ok(req) = self.request(&format!("/library/sections/{section}/refresh")) {
                let _ = req.timeout(Duration::from_secs(5)).send();
            }
        }
    }
}

fn url_query(id: &str, code: &str) -> String {
    let mut url = Url::parse("https://app.plex.tv").expect("static URL");
    url.query_pairs_mut()
        .append_pair("clientID", id)
        .append_pair("code", code)
        .append_pair("context[device][product]", "Sonic");
    url.query().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(sections: &[(&str, &str)]) -> Plex {
        Plex {
            http: Client::new(),
            account: Account {
                token: String::new(),
                client_id: String::new(),
                server: None,
            },
            endpoint: Arc::new(RwLock::new(Endpoint {
                url: Url::parse("http://127.0.0.1:32400").unwrap(),
                local: true,
            })),
            reconnecting: Arc::new(Mutex::new(None)),
            token: String::new(),
            library: sections
                .first()
                .map(|(key, _)| key.to_string())
                .unwrap_or_default(),
            sections: sections
                .iter()
                .map(|(k, t)| (k.to_string(), t.to_string()))
                .collect(),
            server_id: String::new(),
        }
    }

    #[test]
    fn unmeasured_songs_play_at_the_usual_level() {
        assert_eq!(middle_gain(Vec::new()), -9.0);
        let mut gains = vec![-10.5; 30];
        gains.extend([f32::NAN, 3.0, -2.0]);
        assert_eq!(middle_gain(gains), -10.5);
        assert_eq!(middle_gain(vec![4.0; 30]), 0.0);
        assert!(level(None, false) < 0.8);
        let known = Loudness { track_gain: Some(-6.0), ..Default::default() };
        assert_eq!(level(Some(known), false), known.gain(false));
    }

    #[test]
    fn library_choice_defaults_to_all_and_ignores_removed_libraries() {
        let plex = server(&[("1", "Music"), ("4", "Soundtracks"), ("7", "Live")]);
        let all = vec!["1".to_string(), "4".to_string(), "7".to_string()];
        assert_eq!(plex.chosen_sections(&[]), all);
        assert_eq!(plex.chosen_sections(&["7".into(), "1".into()]), ["1", "7"]);
        // A saved library that no longer exists is dropped; if none remain, show all.
        assert_eq!(plex.chosen_sections(&["4".into(), "9".into()]), ["4"]);
        assert_eq!(plex.chosen_sections(&["9".into()]), all);
    }
}
