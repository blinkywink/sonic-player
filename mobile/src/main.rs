//! Sonic for iPhone: albums (A–Z by artist, searchable), an album's songs, playback
//! with a simple queue and a full-screen player, Last.fm scrobbling, EQ and Plex
//! settings. Shares Sonic's Plex, streaming, lyrics, EQ and Last.fm code with the
//! desktop app; on a desktop it runs in a phone-sized window for testing.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[allow(dead_code)] // Shared with the desktop app.
#[path = "../../native/src/cache.rs"]
mod cache;
mod covers;
mod credentials;
#[allow(dead_code)] // Shared with the desktop app, which uses more of it.
#[path = "../../native/src/eq.rs"]
mod eq;
#[cfg(target_os = "ios")]
mod ios;
/// Desktop test builds have no system media controls.
#[cfg(not(target_os = "ios"))]
mod ios {
    use crate::{NowPlaying, Remote};
    pub fn start_remote_commands() {}
    pub fn watch_audio_session() {}
    pub fn take_commands() -> Vec<Remote> {
        Vec::new()
    }
    pub fn artwork_key() -> Option<String> {
        None
    }
    pub fn set_artwork(_key: &str, _bytes: &[u8]) {}
    pub fn now_playing(_info: Option<&NowPlaying>) {}
    pub fn open_url(url: &str) {
        let _ = open::that_detached(url);
    }
    pub fn open_pending() {}
    pub fn is_active() -> bool {
        true
    }
    pub fn in_background() -> bool {
        false
    }
}
#[allow(dead_code)] // Shared with the desktop app, which uses more of it.
#[path = "../../native/src/hub.rs"]
mod hub;
#[allow(dead_code)] // Shared with the desktop app, which uses more of it.
#[path = "../../native/src/jam.rs"]
mod jam;
#[path = "../../native/src/lastfm.rs"]
mod lastfm;
#[cfg(not(target_os = "ios"))]
#[path = "../../native/src/local.rs"]
mod local;
#[path = "../../native/src/lyrics.rs"]
mod lyrics;
#[allow(dead_code)] // Shared with the desktop app, which uses more of it.
#[path = "../../native/src/plex.rs"]
mod plex;
#[allow(dead_code)] // Shared with the desktop app, which uses more of it.
#[path = "../../native/src/stream.rs"]
mod stream;

use anyhow::{Context, Result};
use plex::{Entry, Plex};
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink};
use serde::{Deserialize, Serialize};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io::{BufReader, Read, Seek},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

slint::include_modules!();

/// Covers are shown at most ~170 pt wide (about 510 px on a 3x screen); 640 px keeps
/// them crisp on every phone screen while keeping cache sizes reasonable.
const COVER_SIZE: u32 = 640;
/// Small copies of every cover stay in memory, shown until the sharp one is there.
const SMALL_COVER: u32 = 160;
/// Covers downloaded to the phone ahead of time, at most (about 80 KB each).
const SAVED_COVERS: usize = 1500;
/// How long before a cover that couldn't be loaded is tried again.
const ART_RETRY: Duration = Duration::from_secs(60);
/// Lock screen artwork size (the system scales it down as needed).
const NOW_ART_SIZE: u32 = 1024;
/// How often failed scrobbles are retried.
const SCROBBLE_RETRY: Duration = Duration::from_secs(120);

type Art = SharedPixelBuffer<Rgba8Pixel>;

trait AudioInput: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> AudioInput for T {}

enum Event {
    Library(Result<(Plex, Vec<Entry>)>),
    NoPlex,
    #[cfg(not(target_os = "ios"))]
    Local(Result<Vec<(Entry, Vec<Entry>)>>),
    Tracks(String, Result<Vec<Entry>>),
    Art(String, Option<Art>),
    /// A small copy of a cover, from the run with this number.
    SmallArt(u64, String, Art),
    Audio(u64, Result<(Decoder<BufReader<Box<dyn AudioInput>>>, Option<plex::Loudness>)>),
    /// A song's lyrics; an error means the lookup itself failed (offline).
    Lyrics(String, Result<Option<Vec<lyrics::Line>>>),
    /// Full-size cover (encoded) for the lock screen, by album key.
    NowArt(String, Option<Vec<u8>>),
    /// An album's tracks to add to the queue (fetched because they weren't saved).
    Enqueue(Result<Vec<Entry>>),
    /// The same, to play right after the current song.
    PlayNext(Result<Vec<Entry>>),
    /// Album tracks loaded in bulk (replacing the saved ones after a refresh).
    TracksLoaded(HashMap<String, Vec<Entry>>, bool),
    /// The next song, opened ahead of time for gapless playback.
    Next(u64, String, Result<(Decoder<BufReader<Box<dyn AudioInput>>>, Option<plex::Loudness>)>),
    FmRestored(Option<lastfm::Session>),
    FmPending(u64, Result<lastfm::Pending>),
    FmConnected(u64, Result<lastfm::Session>),
    /// Scrobbles that still need sending (failed for now), and the last error.
    FmUnsent(Vec<Scrobble>, Option<String>),
    /// Listen along: the jam changed, or its connection did.
    Jam(jam::Message),
    /// Soulseek / Add music screen.
    SlskSearch(u64, Result<Vec<hub::SlskResult>>),
    SlskCover(u64, usize, Option<Art>),
    /// A "Get" was accepted (or not): the search it belongs to, the row, the download's id.
    SlskDownloadDone(u64, usize, Result<String>),
    SlskDownloads(u64, Result<Vec<hub::SlskDownload>>),
    SlskDownloadCover(String, Option<Art>),
    /// Cancel, retry or clear was sent.
    SlskJob(Result<()>),
    /// Album deletion result.
    Deleted(String, Result<()>),
    /// High-res cover picker.
    CoversFound(u64, Result<Vec<hub::CoverCandidate>>),
    CoverPreview(u64, usize, Option<Art>),
    CoverApplied(String, Result<Vec<u8>>),
}

/// A command from the lock screen, Control Center, headphones or car.
#[derive(Clone, Copy)]
pub enum Remote {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Seek(f64),
    /// A call or another app took the audio.
    Interrupted,
    /// The interruption ended; resume if iOS says so.
    InterruptionEnded(bool),
    /// Headphones or a speaker were disconnected (pause, like the Music app).
    Unplugged,
    /// iOS restarted its audio system; the old output no longer works.
    MediaReset,
}

/// The queue and position, restored on the next launch.
#[derive(Deserialize, Serialize)]
struct Session {
    queue: Vec<Entry>,
    current: usize,
    position: f32,
    #[serde(default)]
    edited: bool,
}

/// What the system media controls show.
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    pub elapsed: f64,
    pub playing: bool,
    pub art_key: String,
    /// The song's number on its album and how many songs the album has (0 when
    /// unknown), and its place in the queue: cars and CarPlay show these.
    pub track_number: u32,
    pub track_count: u32,
    pub queue_index: usize,
    pub queue_count: usize,
}

#[derive(Clone, Deserialize, Serialize)]
struct Scrobble {
    track: Entry,
    started_at: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    /// Plex music libraries to show; empty shows all.
    libraries: Vec<String>,
    /// Albums per row in the library (2–4).
    columns: u32,
    /// 0 artist, 1 recently added, 2 album name, 3 newest release.
    sort: u32,
    eq_preset: usize,
    normalizer: bool,
    online_lyrics: bool,
    /// Plex address to try away from home, e.g. "203.0.113.7:25565".
    server_address: String,
    /// Listen along: your name and picture (small JPEG, base64), the relay address
    /// for when you're away from home, and this install's id.
    jam_name: String,
    jam_avatar: String,
    jam_server: String,
    jam_client: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            libraries: Vec::new(),
            columns: 3,
            sort: 0,
            eq_preset: 0,
            normalizer: true,
            online_lyrics: true,
            server_address: String::new(),
            jam_name: String::new(),
            jam_avatar: String::new(),
            jam_server: String::new(),
            jam_client: String::new(),
        }
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

/// Settings and unsent scrobbles (kept).
fn data_path(name: &str) -> Option<PathBuf> {
    Some(home()?.join("Library/Application Support/Sonic").join(name))
}

/// Album list and covers (may be cleared by iOS).
fn cache_path(name: &str) -> Option<PathBuf> {
    Some(home()?.join("Library/Caches/Sonic").join(name))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: Option<PathBuf>) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path?).ok()?).ok()
}

fn write_bytes(path: Option<PathBuf>, bytes: &[u8]) {
    let Some(path) = path else { return };
    // Never leave a half-written file behind if the app is closed mid-save.
    let _ = cache::write_atomic(&path, bytes);
}

/// Cover size for the album grid: smaller tiles need fewer pixels (and memory).
fn cover_px(columns: u32) -> u32 {
    match columns {
        0..=2 => COVER_SIZE,
        3 => 256,
        _ => 200,
    }
}

/// Sharp covers kept in memory (up to about 100 MB); the ones seen longest ago
/// are dropped and reload from the phone.
fn cover_limit(columns: u32) -> usize {
    match columns {
        0..=2 => 60,
        3 => 300,
        _ => 500,
    }
}

fn write_json<T: Serialize>(path: Option<PathBuf>, value: &T) {
    if let Ok(bytes) = serde_json::to_vec(value) {
        write_bytes(path, &bytes);
    }
}

fn cover_file(key: &str) -> Option<PathBuf> {
    let name: String = key.chars().filter(char::is_ascii_alphanumeric).collect();
    if name.is_empty() {
        return None;
    }
    // Not in Caches: iOS empties that when it likes.
    data_path(&format!("covers/{name}.jpg"))
}

/// Your jam name, or a friendly default.
fn jam_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() { "Sonic listener".to_owned() } else { name.chars().take(40).collect() }
}

/// A jam picture (base64 JPEG) as an image; empty when there's none.
/// A jam picture as an image. Decoded once per picture: the member list is
/// rebuilt on every jam change, on the UI thread.
fn avatar_image(avatar: &str) -> Image {
    use std::hash::{Hash, Hasher};
    thread_local! {
        static DECODED: std::cell::RefCell<HashMap<u64, Image>> = std::cell::RefCell::new(HashMap::new());
    }
    if avatar.is_empty() {
        return Image::default();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    avatar.hash(&mut hasher);
    let key = hasher.finish();
    if let Some(image) = DECODED.with(|cache| cache.borrow().get(&key).cloned()) {
        return image;
    }
    let image = jam::avatar_pixels(avatar)
        .map(|pixels| {
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height()))
        })
        .unwrap_or_default();
    DECODED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, image.clone());
    });
    image
}

fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Sort text: case-insensitive, ignoring a leading "The ".
fn sort_text(text: &str) -> String {
    let lower = text.trim().to_lowercase();
    lower.strip_prefix("the ").map(str::to_owned).unwrap_or(lower)
}

/// Artist A–Z, then each artist's albums newest first; or another order from `Settings::sort`.
fn sort_albums(albums: &mut [Entry], sort: u32) {
    albums.sort_by_cached_key(|album| {
        (sort_text(&album.parent_title), std::cmp::Reverse(album.year), sort_text(&album.title))
    });
    match sort {
        1 => albums.sort_by_key(|album| std::cmp::Reverse(album.added_at)),
        2 => albums.sort_by_cached_key(|album| sort_text(&album.title)),
        3 => albums.sort_by_key(|album| std::cmp::Reverse(album.year)),
        _ => {}
    }
}

struct App {
    tx: Sender<Event>,
    settings: Settings,
    plex: Option<Plex>,
    albums: Vec<Entry>,
    /// Album indices shown in each grid row (after search).
    rows: Vec<Vec<usize>>,
    query: String,
    tracks: HashMap<String, Vec<Entry>>,
    open_album: String,
    art: covers::Covers<Image>,
    /// The latest run that saves covers; older ones stop.
    cover_run: Arc<AtomicU64>,
    pending_art: HashSet<String>,
    /// Covers that couldn't be loaded, and when, so they aren't asked for again
    /// several times a second.
    failed_art: HashMap<String, Instant>,
    queue: Vec<Entry>,
    current: usize,
    generation: u64,
    stream: Option<OutputStream>,
    sink: Option<Arc<Sink>>,
    playing: bool,
    equalizer: Arc<eq::Settings>,
    album_model: Rc<VecModel<AlbumItem>>,
    lyrics_cache: HashMap<String, Option<Vec<lyrics::Line>>>,
    lyrics_pending: HashSet<String>,
    lyrics_key: String,
    lyrics_chars: usize,
    lyric_index: i32,
    /// Album whose full-size lock screen cover is being fetched.
    now_art_pending: String,
    fm_session: Option<lastfm::Session>,
    fm_generation: u64,
    /// When the current song started (Unix seconds), how long it has really played,
    /// and whether it has been scrobbled.
    fm_started: Option<u64>,
    fm_listened: Duration,
    fm_done: bool,
    fm_unsent: Vec<Scrobble>,
    fm_sending: bool,
    fm_last_retry: Instant,
    last_tick: Instant,
    /// Whether the queue was shuffled (leveling then uses track gain).
    shuffled: bool,
    /// The queue was changed by hand (songs added or removed, or it came from a
    /// jam). Until then it's just the album that was played, and tapping a song
    /// from another album replaces it instead of keeping it.
    queue_edited: bool,
    /// The next song being preloaded (key), and whether it's queued in the stream
    /// right behind the current one; its leveling note for when it starts.
    next: Option<(String, bool)>,
    next_note: String,
    /// The next library load re-fetches every track's loudness (pull to refresh).
    reload_all_loudness: bool,
    /// Where the song was at the last tick, and how often it has been resumed after
    /// the stream dropped out (so a flaky connection doesn't skip the song).
    last_position: f32,
    resumes: u32,
    resume_at: Option<f32>,
    /// Whether the app was on screen at the last tick.
    was_active: bool,
    /// In the background (see `enter_background`).
    backgrounded: bool,
    /// Stall watchdog: when playback last moved, and where it was.
    last_moved: Instant,
    last_seen_position: f32,
    /// Last keep-alive ping to the server while playing.
    last_ping: Instant,
    last_session_save: Instant,
    /// Where to start a song when it next opens (a restored session, the spot it
    /// was paused at in the background, a jam): its key and the seconds. Only that
    /// song uses it; another song you pick starts from the top.
    start_at: Option<(String, f32)>,
    /// Paused by an interruption (a call), to resume afterwards.
    interrupted: bool,
    /// The song restored from last time, preloaded once Plex connects.
    restored: Option<Entry>,
    /// Listen along: the relay connection, the last jam seen (and when), what was
    /// last shared or applied, where the song was a moment ago (to notice seeks),
    /// and a short pause after applying someone else's change (so it isn't echoed).
    jam: Option<jam::Jam>,
    jam_snapshot: Option<(jam::Snapshot, Instant)>,
    jam_sig: (Vec<String>, usize, bool),
    jam_seen: (f32, Instant, bool),
    jam_quiet_until: Instant,
    /// The jam's song that couldn't be played here (its key). Your failure isn't
    /// shared as a pause or skip for everyone.
    jam_failed: Option<String>,
    /// You seeked or restarted the song: share it even right after a jam update.
    jam_dirty: bool,
    /// Join was pressed before the first look at the jam; decided when it comes.
    jam_join_pending: bool,
    /// When playback was last nudged back in line with the jam.
    jam_drift_checked: Instant,
    /// When this app last shared a change with the jam.
    jam_pushed_at: Instant,
    /// When a jam position in `start_at` was worked out, so a slow load catches up.
    start_at_clock: Option<Instant>,
    /// A song is being opened (the sink appears when it's ready).
    loading: bool,
    /// Set when the audio in use is let go, so a download it is waiting on stops
    /// waiting at once (see `release_audio`). Each new song gets a fresh one.
    cancel: Arc<AtomicBool>,
    /// Album tracks / lyrics changed since they were last saved (and when), so a
    /// burst of changes is written to disk once instead of once per change.
    tracks_dirty: Option<Instant>,
    lyrics_dirty: Option<Instant>,
    /// Soulseek / Add music screen state.
    slsk_gen: u64,
    slsk_items: Vec<hub::SlskResult>,
    slsk_poll_at: Instant,
    /// Replies to polls sent before the last change are ignored.
    slsk_poll_gen: u64,
    /// Rows of the current search that were asked for, and their download ids.
    slsk_asked: HashMap<usize, String>,
    /// Downloads still going, and the ones known to have ended (None before the first look).
    slsk_active: usize,
    /// Something still searches for missing songs.
    slsk_looking: bool,
    slsk_ended: Option<HashSet<String>>,
    slsk_dl_ids: Vec<String>,
    slsk_covers: HashMap<String, Image>,
    slsk_covers_pending: HashSet<String>,
    slsk_model: Rc<VecModel<SlskItem>>,
    slsk_dl_model: Rc<VecModel<SlskDownloadItem>>,
    /// Delete confirmation target (album rating key).
    pending_delete: Option<String>,
    /// Cover picker state.
    cover_picker_gen: u64,
    cover_picker_album: String,
    cover_choices: Vec<hub::CoverCandidate>,
    cover_model: Rc<VecModel<CoverChoice>>,
}

impl App {
    fn publish_albums(&mut self, ui: &MobileApp) {
        self.album_model.set_vec(
            self.albums
                .iter()
                .map(|album| AlbumItem {
                    key: album.rating_key.as_str().into(),
                    title: album.title.as_str().into(),
                    artist: album.parent_title.as_str().into(),
                    art: self.art.get(&album.rating_key).cloned().unwrap_or_default(),
                })
                .collect::<Vec<_>>(),
        );
        self.publish_rows(ui);
    }

    /// Lays the (searched) albums out in rows of the chosen width.
    fn publish_rows(&mut self, ui: &MobileApp) {
        let columns = self.settings.columns.clamp(2, 4) as usize;
        let query = self.query.trim().to_lowercase();
        // A song's name finds the album it's on.
        let with_song: std::collections::HashSet<&str> = if query.chars().count() < 2 {
            Default::default()
        } else {
            self.tracks
                .iter()
                .filter(|(_, tracks)| tracks.iter().any(|track| track.title.to_lowercase().contains(&query)))
                .map(|(album, _)| album.as_str())
                .collect()
        };
        let (mut visible, mut by_song) = (Vec::new(), Vec::new());
        for (index, album) in self.albums.iter().enumerate() {
            if query.is_empty()
                || album.title.to_lowercase().contains(&query)
                || album.parent_title.to_lowercase().contains(&query)
            {
                visible.push(index);
            } else if with_song.contains(album.rating_key.as_str()) {
                by_song.push(index);
            }
        }
        visible.extend(by_song);
        self.rows = visible.chunks(columns).map(<[usize]>::to_vec).collect();
        ui.set_columns(columns as i32);
        // One empty row at the end leaves room to scroll clear of the floating bars.
        let room = Vec::new();
        ui.set_album_rows(ModelRc::new(VecModel::from(
            self.rows
                .iter()
                .chain((!self.rows.is_empty()).then_some(&room))
                .map(|row| AlbumRow {
                    items: ModelRc::new(VecModel::from(row.iter().map(|&i| i as i32).collect::<Vec<_>>())),
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn publish_libraries(&self, ui: &MobileApp) {
        let Some(plex) = &self.plex else {
            ui.set_libraries(ModelRc::default());
            return;
        };
        let chosen = plex.chosen_sections(&self.settings.libraries);
        ui.set_libraries(ModelRc::new(VecModel::from(
            plex.sections
                .iter()
                .map(|(key, title)| LibraryItem {
                    title: if title.is_empty() { "Music".into() } else { title.as_str().into() },
                    selected: chosen.contains(key),
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn publish_settings(&self, ui: &MobileApp) {
        ui.set_columns(self.settings.columns.clamp(2, 4) as i32);
        ui.set_sort(self.settings.sort.min(3) as i32);
        ui.set_eq_preset(self.settings.eq_preset.min(eq::PRESETS.len() - 1) as i32);
        ui.set_normalizer(self.settings.normalizer);
        ui.set_online_lyrics(self.settings.online_lyrics);
        ui.set_jam_name(self.settings.jam_name.as_str().into());
        ui.set_jam_server(self.settings.jam_server.as_str().into());
        ui.set_jam_avatar(avatar_image(&self.settings.jam_avatar));
    }

    /// Connects to the jam relay (watching who's listening) once Plex is up.
    fn hub_candidates(&self) -> Vec<String> {
        jam::candidates(self.plex.as_ref().map(Plex::server), &self.settings.jam_server)
    }

    fn poll_slsk_downloads(&mut self) {
        self.slsk_poll_at = Instant::now();
        let Some(plex) = self.plex.clone() else { return };
        let candidates = self.hub_candidates();
        if candidates.is_empty() {
            return;
        }
        let token = plex.account_token();
        let (tx, generation) = (self.tx.clone(), self.slsk_poll_gen);
        thread::spawn(move || {
            let _ = tx.send(Event::SlskDownloads(generation, hub::downloads(&candidates, &token)));
        });
    }

    fn show_downloads(&mut self, ui: &MobileApp, list: Vec<hub::SlskDownload>) {
        for url in list.iter().map(|dl| &dl.cover).filter(|url| !url.is_empty()) {
            if !self.slsk_covers.contains_key(url) && self.slsk_covers_pending.insert(url.clone()) {
                let (url, tx) = (url.clone(), self.tx.clone());
                thread::spawn(move || {
                    let art = hub::fetch_image_bytes(&url).and_then(|bytes| decode(&bytes, 144));
                    let _ = tx.send(Event::SlskDownloadCover(url, art));
                });
            }
        }
        let rows: Vec<SlskDownloadItem> = list
            .iter()
            .map(|dl| SlskDownloadItem {
                id: dl.id.as_str().into(),
                title: dl.title.as_str().into(),
                detail: dl.line().into(),
                status: dl.shown_status().into(),
                percent: dl.percent,
                cover: self.slsk_covers.get(&dl.cover).cloned().unwrap_or_default(),
            })
            .collect();
        // The same downloads: update them in place, so the bars glide and taps aren't lost.
        let ids: Vec<String> = list.iter().map(|dl| dl.id.clone()).collect();
        if ids == self.slsk_dl_ids {
            for (index, row) in rows.into_iter().enumerate() {
                if self.slsk_dl_model.row_data(index).as_ref() != Some(&row) {
                    self.slsk_dl_model.set_row_data(index, row);
                }
            }
        } else {
            self.slsk_dl_model.set_vec(rows);
            self.slsk_dl_ids = ids;
        }
        self.slsk_active = list.iter().filter(|dl| !dl.finished()).count();
        self.slsk_looking = list.iter().any(|dl| dl.looking);
        ui.set_slsk_active(self.slsk_active as i32);
        ui.set_slsk_finished(list.iter().any(|dl| dl.finished() && !dl.looking));

        // Keep the buttons in the search results in step.
        for (&index, id) in &self.slsk_asked {
            let state = match list.iter().find(|dl| dl.id == *id).map(|dl| dl.status.as_str()) {
                Some("done" | "partial") => "owned",
                None | Some("failed") => "",
                Some(_) => "added",
            };
            if !id.is_empty()
                && let Some(mut row) = self.slsk_model.row_data(index)
                && row.state != state
            {
                row.state = state.into();
                self.slsk_model.set_row_data(index, row);
            }
        }

        // Something just ended: bring new music into the library.
        let ended: HashSet<String> = list.iter().filter(|dl| dl.finished()).map(|dl| dl.id.clone()).collect();
        if let Some(before) = self.slsk_ended.replace(ended) {
            let new: Vec<_> = list.iter().filter(|dl| dl.finished() && !before.contains(&dl.id)).collect();
            if new.iter().any(|dl| dl.status != "failed")
                && let Some(plex) = self.plex.clone()
            {
                let (tx, wanted) = (self.tx.clone(), self.settings.libraries.clone());
                thread::spawn(move || {
                    plex.refresh_sections(&wanted);
                    thread::sleep(Duration::from_secs(6));
                    if let Ok(albums) = plex.albums(&wanted) {
                        let _ = tx.send(Event::Library(Ok((plex, albums))));
                    }
                });
            }
        }
    }

    /// What's already in the library, to mark it in search results.
    fn owned(&self) -> hub::Owned {
        let mut owned = hub::Owned::default();
        for album in &self.albums {
            owned.add(false, &album.title, &album.parent_title);
        }
        for track in self.tracks.values().flatten() {
            owned.add(true, &track.title, track.artist());
        }
        owned
    }

    fn start_jam(&mut self) {
        let Some(plex) = &self.plex else { return };
        if self.jam.is_some() {
            return;
        }
        if self.settings.jam_client.is_empty() {
            self.settings.jam_client = jam::new_client_id();
            self.save_settings();
        }
        let candidates = jam::candidates(Some(plex.server()), &self.settings.jam_server);
        if candidates.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        self.jam = Some(jam::Jam::start(
            candidates,
            plex.account_token(),
            self.settings.jam_client.clone(),
            jam_name(&self.settings.jam_name),
            self.settings.jam_avatar.clone(),
            move |message| {
                let _ = tx.send(Event::Jam(message));
            },
        ));
    }

    fn publish_jam(&self, ui: &MobileApp, snapshot: &jam::Snapshot) {
        let me = self.jam.as_ref().map(|jam| jam.client().to_owned()).unwrap_or_default();
        let members: Vec<JamMember> = snapshot
            .members
            .iter()
            .map(|member| {
                let avatar = avatar_image(&member.avatar);
                JamMember {
                    name: member.name.as_str().into(),
                    has_avatar: avatar.size().width > 0,
                    avatar,
                    me: member.client == me,
                }
            })
            .collect();
        ui.set_jam_members(ModelRc::new(VecModel::from(members)));
        ui.set_jam_joined(self.jam.as_ref().is_some_and(jam::Jam::joined));
    }

    fn position_now(&self, ui: &MobileApp) -> f32 {
        self.sink.as_ref().map_or_else(|| ui.get_position(), |sink| sink.get_pos().as_secs_f32())
    }

    /// Shares this app's queue and playback with the jam.
    fn push_jam(&mut self, ui: &MobileApp) {
        let Some(jam) = &self.jam else { return };
        let playback = jam::Playback {
            queue: self.queue.clone(),
            current: self.current,
            playing: self.playing,
            position: self.position_now(ui),
            ..Default::default()
        };
        self.jam_sig = (playback.keys(), self.current, self.playing);
        self.jam_pushed_at = Instant::now();
        jam.push(playback);
    }

    /// Plays what the jam plays: the same queue, the same song at the same spot,
    /// playing or paused to match.
    fn apply_jam(&mut self, ui: &MobileApp, snapshot: &jam::Snapshot, received: Instant, force: bool) {
        let Some(jam) = self.jam.clone() else { return };
        if !jam.joined() {
            return;
        }
        let Some(state) = &snapshot.state else {
            // An empty jam: it starts with your queue.
            self.push_jam(ui);
            return;
        };
        if state.by == jam.client() && !force {
            return;
        }
        let position = snapshot.position_now(received);
        if state.queue.is_empty() {
            // Someone cleared the jam's queue: stop here too.
            if !self.queue.is_empty() {
                self.stop(ui);
                self.queue.clear();
                self.current = 0;
                self.publish_queue(ui);
                self.publish_now_playing(ui);
            }
            self.jam_sig = (Vec::new(), 0, false);
            self.jam_quiet_until = Instant::now() + Duration::from_secs(3);
            return;
        }
        let keys = state.keys();
        let local: Vec<String> = self.queue.iter().map(|track| track.rating_key.clone()).collect();
        if local != keys {
            self.queue = state.queue.clone();
            self.shuffled = true;
            // A shared queue: never wipe it just because someone plays an album.
            self.queue_edited = true;
            self.publish_queue(ui);
        }
        if state.current < self.queue.len() {
            let key = self.queue[state.current].rating_key.clone();
            let failed_here = self.jam_failed.as_ref() == Some(&key);
            let idle = self.sink.is_none() && !self.loading && !failed_here;
            if self.current != state.current || idle {
                self.jam_failed = None;
                self.current = state.current;
                self.start_at = Some((key.clone(), position));
                self.start_at_clock = Some(Instant::now());
                self.start_current(ui);
                self.playing = state.playing;
                ui.set_playing(self.playing);
            } else if failed_here || self.loading {
                // Can't play this one here (wait for the next song), or it's
                // still opening; just follow play/pause for when it starts.
                self.playing = state.playing && !failed_here;
                ui.set_playing(self.playing);
            } else {
                if state.playing != self.playing {
                    self.toggle(ui);
                }
                if (self.position_now(ui) - position).abs() > 2.0 {
                    self.seek(position);
                    ui.set_position(position);
                }
            }
        }
        // What this app now plays, so the next tick doesn't see a difference to
        // share (even when the jam's song couldn't be applied here).
        let local = self.queue.iter().map(|track| track.rating_key.clone()).collect();
        self.jam_sig = (local, self.current, state.playing);
        self.jam_seen = (position, Instant::now(), state.playing);
        self.jam_quiet_until = Instant::now() + Duration::from_secs(3);
        self.jam_drift_checked = Instant::now();
    }

    /// Stops listening along entirely (signing out, or a different server).
    fn end_jam(&mut self, ui: &MobileApp) {
        if let Some(jam) = self.jam.take() {
            jam.stop();
        }
        self.jam_snapshot = None;
        self.jam_failed = None;
        self.jam_join_pending = false;
        ui.set_jam_joined(false);
        ui.set_jam_members(ModelRc::default());
        ui.set_jam_status("".into());
    }

    /// Each tick while in a jam: share anything you changed (queue, song,
    /// play/pause, a seek), and stay in time with everyone.
    fn jam_tick(&mut self, ui: &MobileApp) {
        let joined = self.jam.as_ref().is_some_and(jam::Jam::joined);
        let position = self.position_now(ui);
        let (seen, at, was_playing) = self.jam_seen;
        self.jam_seen = (position, Instant::now(), self.playing);
        if !joined {
            self.jam_dirty = false;
            return;
        }
        let sig = (self.queue.iter().map(|track| track.rating_key.clone()).collect::<Vec<_>>(), self.current, self.playing);
        // This app couldn't play the jam's song: that isn't news for everyone.
        if self.jam_failed.is_some()
            && self.jam_failed.as_deref() == self.queue.get(self.current).map(|track| track.rating_key.as_str())
        {
            self.jam_sig = sig;
            return;
        }
        // Opening a song moves the position on its own; that isn't a change, but
        // picking another song or pausing is.
        if self.loading || self.sink.is_none() {
            if Instant::now() >= self.jam_quiet_until && sig != self.jam_sig {
                self.push_jam(ui);
            }
            return;
        }
        if std::mem::take(&mut self.jam_dirty) {
            self.push_jam(ui);
            return;
        }
        if Instant::now() < self.jam_quiet_until {
            return;
        }
        let expected = if was_playing { seen + at.elapsed().as_secs_f32() } else { seen };
        if sig != self.jam_sig || (position - expected).abs() > 2.5 {
            self.push_jam(ui);
            return;
        }
        // Every 10 seconds, if this app drifted more than a second from the jam
        // (a slow load, a buffering hiccup), quietly seek back in line.
        if self.jam_drift_checked.elapsed() < Duration::from_secs(10) || !self.playing {
            return;
        }
        self.jam_drift_checked = Instant::now();
        let Some((snapshot, received)) = &self.jam_snapshot else { return };
        // Your own last change hasn't come back from the relay yet: this jam
        // position is out of date, don't pull you back to it.
        if *received < self.jam_pushed_at {
            return;
        }
        let Some(state) = &snapshot.state else { return };
        let same_song = state.current == self.current
            && state.queue.get(state.current).map(|t| &t.rating_key)
                == self.queue.get(self.current).map(|t| &t.rating_key);
        let length = self.queue.get(self.current).map_or(0.0, |t| t.duration as f32 / 1000.0);
        let target = snapshot.position_now(*received);
        if same_song && state.playing && (target - position).abs() > 1.0 && target < length - 2.0 {
            self.seek(target);
            ui.set_position(target);
            self.jam_seen = (target, Instant::now(), true);
        }
    }

    fn save_settings(&self) {
        write_json(data_path("mobile.json"), &self.settings);
    }

    fn apply_audio_settings(&self) {
        let preset = self.settings.eq_preset.min(eq::PRESETS.len() - 1);
        self.equalizer.update(&eq::PRESETS[preset], 0.0);
        self.equalizer.set_normalizer(self.settings.normalizer);
    }

    fn reload_plex(&self, ui: &MobileApp) {
        let Some(plex) = self.plex.clone() else { return };
        ui.set_connecting(true);
        ui.set_status("Loading your library…".into());
        let (tx, wanted) = (self.tx.clone(), self.settings.libraries.clone());
        thread::spawn(move || {
            let result = plex.albums(&wanted).map(|albums| (plex, albums));
            let _ = tx.send(Event::Library(result));
        });
    }

    /// Requests covers for grid rows `first .. first + count`, then for the screens
    /// after and before them, so they're ready when you scroll there.
    fn request_art(&mut self, first_row: usize, rows: usize) {
        let before = first_row.saturating_sub(rows);
        let wanted: Vec<usize> = (first_row..first_row + 2 * rows)
            .chain((before..first_row).rev())
            .filter_map(|row| self.rows.get(row))
            .flatten()
            .copied()
            .collect();
        // The ones on screen are marked last: they're the last to be dropped.
        for index in wanted.iter().rev() {
            if let Some(album) = self.albums.get(*index) {
                self.art.touch(&album.rating_key);
            }
        }
        for index in wanted {
            // This runs a few times a second: skip covers that are loaded, on
            // their way or don't exist before doing any real work.
            let Some(album) = self.albums.get(index) else { continue };
            if self.art.is_sharp(&album.rating_key)
                || self.pending_art.contains(&album.rating_key)
                || self.failed_art.get(&album.rating_key).is_some_and(|at| at.elapsed() < ART_RETRY)
                || (album.thumb.is_empty() && album.local_path.is_none())
            {
                continue;
            }
            let album = album.clone();
            // Covers saved on disk load right away; only downloads are limited.
            let saved = cover_file(&album.rating_key).is_some_and(|file| file.is_file());
            if !saved && self.pending_art.len() >= 6 {
                continue;
            }
            if self.pending_art.len() >= 24 {
                break;
            }
            self.fetch_art(&album);
        }
    }

    /// Downloads every cover that isn't on the phone yet, and makes the small
    /// copies, in the background.
    fn save_covers(&mut self, changed: &HashSet<String>) {
        let run = self.cover_run.fetch_add(1, Ordering::SeqCst) + 1;
        let mut wanted: Vec<(String, String)> = self
            .albums
            .iter()
            .filter(|album| !album.thumb.is_empty())
            .take(SAVED_COVERS)
            .filter(|album| {
                changed.contains(&album.rating_key)
                    || !self.art.has_small(&album.rating_key)
                    || !cover_file(&album.rating_key).is_some_and(|file| file.is_file())
            })
            .map(|album| (album.rating_key.clone(), album.thumb.clone()))
            .collect();
        wanted.reverse();
        let wanted = Arc::new(Mutex::new(wanted));
        for _ in 0..3 {
            let (wanted, current, plex, tx) =
                (wanted.clone(), self.cover_run.clone(), self.plex.clone(), self.tx.clone());
            thread::spawn(move || {
                loop {
                    let next = wanted.lock().ok().and_then(|mut list| list.pop());
                    let Some((key, thumb)) = next else { break };
                    let file = cover_file(&key);
                    let saved = file.as_ref().and_then(|file| std::fs::read(file).ok());
                    let download = saved.is_none();
                    let Some(bytes) = saved.or_else(|| plex_cover_bytes(plex.as_ref()?, &thumb, COVER_SIZE)) else {
                        continue;
                    };
                    let Some(small) = decode(&bytes, SMALL_COVER) else { continue };
                    // Signed out or refreshed meanwhile: this cover may be an old one.
                    if current.load(Ordering::SeqCst) != run {
                        break;
                    }
                    if download {
                        write_bytes(file, &bytes);
                    }
                    let _ = tx.send(Event::SmallArt(run, key, small));
                }
            });
        }
    }

    /// Decodes the first screenful of saved covers before the library shows, so
    /// reopening the app doesn't flash empty tiles.
    fn load_saved_art(&mut self, ui: &MobileApp, count: usize) {
        let size = cover_px(self.settings.columns);
        let first: Vec<usize> = self.rows.iter().flatten().copied().take(count).collect();
        for index in first {
            let Some(album) = self.albums.get(index) else { continue };
            let key = album.rating_key.clone();
            if self.art.is_sharp(&key) {
                continue;
            }
            if let Some(art) = cover_file(&key)
                .and_then(|file| std::fs::read(file).ok())
                .and_then(|bytes| decode(&bytes, size))
            {
                self.store_art(ui, key, art);
            }
        }
    }

    fn fetch_art(&mut self, album: &Entry) {
        let key = album.rating_key.clone();
        if self.art.is_sharp(&key) || self.pending_art.contains(&key) {
            return;
        }
        let plex = self.plex.clone();
        let (thumb, path) = (album.thumb.clone(), album.local_path.clone());
        if thumb.is_empty() && path.is_none() {
            return;
        }
        self.pending_art.insert(key.clone());
        let (tx, size) = (self.tx.clone(), cover_px(self.settings.columns));
        thread::spawn(move || {
            let art = match (path, plex) {
                #[cfg(not(target_os = "ios"))]
                (Some(path), _) => local::art(&path).and_then(|data| decode(&data, size)),
                (_, plex) => {
                    // Covers are kept on disk, so they show instantly next time.
                    let file = cover_file(&key);
                    match file.as_ref().and_then(|file| std::fs::read(file).ok()) {
                        Some(bytes) => decode(&bytes, size),
                        None => match plex {
                            Some(plex) if !thumb.is_empty() => {
                                plex_cover_bytes(&plex, &thumb, COVER_SIZE).and_then(|bytes| {
                                    let art = decode(&bytes, size);
                                    if art.is_some() {
                                        write_bytes(file, &bytes);
                                    }
                                    art
                                })
                            }
                            _ => None,
                        },
                    }
                }
            };
            let _ = tx.send(Event::Art(key, art));
        });
    }

    fn set_album_art(&self, key: &str, image: Image) {
        if let Some(index) = self.albums.iter().position(|album| album.rating_key == key)
            && let Some(mut row) = self.album_model.row_data(index)
        {
            row.art = image;
            self.album_model.set_row_data(index, row);
        }
    }

    /// Shows the small copy of a cover whose sharp one was dropped.
    fn show_best_art(&self, key: &str) {
        self.set_album_art(key, self.art.get(key).cloned().unwrap_or_default());
    }

    fn store_art(&mut self, ui: &MobileApp, key: String, art: Art) {
        let small = Image::from_rgba8(shrink(&art, SMALL_COVER));
        let image = Image::from_rgba8(art);
        let limit = cover_limit(self.settings.columns);
        for old in self.art.store(&key, image.clone(), small, limit) {
            self.show_best_art(&old);
        }
        self.set_album_art(&key, image.clone());
        if self.open_album == key {
            ui.set_album_art(image);
        }
        if self.queue.iter().skip(self.current).any(|track| track.parent_rating_key == key) {
            self.publish_now_playing(ui);
            self.publish_queue(ui);
        }
    }

    fn open_album(&mut self, ui: &MobileApp, key: &str) {
        let Some(album) = self.albums.iter().find(|a| a.rating_key == key).cloned() else {
            return;
        };
        self.open_album = key.to_owned();
        ui.set_open_album_key(key.into());
        ui.set_album_title(album.title.as_str().into());
        ui.set_album_artist(album.parent_title.as_str().into());
        ui.set_album_year(if album.year > 0 { album.year.to_string().into() } else { "".into() });
        ui.set_album_art(self.art.get(key).cloned().unwrap_or_default());
        ui.set_album_summary("".into());
        ui.set_screen(1);
        self.fetch_art(&album);
        if self.tracks.contains_key(key) {
            ui.set_tracks_loading(false);
            self.publish_tracks(ui);
            // You'll probably play it: have its first song ready.
            if let Some(first) = self.tracks.get(key).and_then(|tracks| tracks.first()) {
                warm(&self.plex, first);
            }
        } else {
            ui.set_tracks(ModelRc::default());
            ui.set_tracks_loading(true);
            let (tx, plex, key) = (self.tx.clone(), self.plex.clone(), key.to_owned());
            thread::spawn(move || {
                let result = plex.context("Plex is disconnected").and_then(|plex| plex.tracks(&album));
                let _ = tx.send(Event::Tracks(key, result));
            });
        }
    }

    fn publish_tracks(&self, ui: &MobileApp) {
        let playing = self.queue.get(self.current).map(|t| t.rating_key.clone());
        let tracks = self.tracks.get(&self.open_album).cloned().unwrap_or_default();
        let minutes = (tracks.iter().map(|track| track.duration).sum::<u64>() + 30_000) / 60_000;
        let songs = if tracks.len() == 1 { "1 song".to_owned() } else { format!("{} songs", tracks.len()) };
        ui.set_album_summary(match minutes {
            _ if tracks.is_empty() => "".into(),
            0..60 => format!("{songs} · {} min", minutes.max(1)).into(),
            _ => format!("{songs} · {} h {} min", minutes / 60, minutes % 60).into(),
        });
        ui.set_tracks(ModelRc::new(VecModel::from(
            tracks
                .iter()
                .enumerate()
                .map(|(index, track)| TrackItem {
                    number: if track.index > 0 { track.index } else { index as u32 + 1 }.to_string().into(),
                    title: track.title.as_str().into(),
                    time: clock(track.duration / 1000).into(),
                    current: playing.as_deref() == Some(track.rating_key.as_str()),
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn cover_for(&self, track: &Entry) -> Image {
        self.art.get(&track.parent_rating_key).cloned().unwrap_or_default()
    }

    fn publish_queue(&self, ui: &MobileApp) {
        ui.set_queue(ModelRc::new(VecModel::from(
            self.queue
                .iter()
                .enumerate()
                .skip(self.current)
                .map(|(index, track)| QueueItem {
                    title: track.title.as_str().into(),
                    artist: track.artist().into(),
                    art: self.cover_for(track),
                    current: index == self.current,
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn publish_now_playing(&self, ui: &MobileApp) {
        let track = self.queue.get(self.current);
        ui.set_has_track(track.is_some());
        if let Some(track) = track {
            ui.set_now_title(track.title.as_str().into());
            ui.set_now_artist(track.artist().into());
            ui.set_now_album(track.parent_title.as_str().into());
            ui.set_now_art(self.cover_for(track));
            ui.set_duration((track.duration as f32 / 1000.0).max(1.0));
        }
        ui.set_playing(self.playing);
        self.publish_system();
    }

    /// Updates the lock screen / Control Center info (position, play state, artwork).
    fn publish_system(&self) {
        // Before the song has opened, the spot it will start at.
        let elapsed = match &self.sink {
            Some(sink) => sink.get_pos().as_secs_f64(),
            None => self.start_at.as_ref().map_or(f64::from(self.last_position), |(_, at)| f64::from(*at)),
        };
        self.publish_system_at(elapsed);
    }

    /// The lock screen info with a known position (a seek hasn't reached the sink
    /// yet when it's published).
    fn publish_system_at(&self, elapsed: f64) {
        let Some(track) = self.queue.get(self.current) else {
            ios::now_playing(None);
            return;
        };
        // The song's number on its album: Plex's, or its place in the album's list.
        let album = self.tracks.get(&track.parent_rating_key);
        let place = || album?.iter().position(|other| other.rating_key == track.rating_key);
        let track_number = if track.index > 0 { track.index } else { place().map_or(0, |at| at as u32 + 1) };
        ios::now_playing(Some(&NowPlaying {
            track_number,
            track_count: album.map_or(0, |tracks| tracks.len() as u32),
            queue_index: self.current,
            queue_count: self.queue.len(),
            title: track.title.clone(),
            artist: track.artist().to_owned(),
            album: track.parent_title.clone(),
            duration: track.duration as f64 / 1000.0,
            elapsed,
            playing: self.playing,
            art_key: track.parent_rating_key.clone(),
        }));
    }

    /// Fetches a full-size cover of the current song's album for the lock screen.
    fn fetch_now_art(&mut self) {
        let Some(track) = self.queue.get(self.current) else { return };
        let key = track.parent_rating_key.clone();
        if ios::artwork_key().as_deref() == Some(key.as_str()) || self.now_art_pending == key {
            return;
        }
        let album = self.albums.iter().find(|a| a.rating_key == key);
        let thumb = [album.map(|a| a.thumb.clone()), Some(track.parent_thumb.clone()), Some(track.thumb.clone())]
            .into_iter()
            .flatten()
            .find(|thumb| !thumb.is_empty());
        let (Some(thumb), Some(plex)) = (thumb, self.plex.clone()) else { return };
        self.now_art_pending.clone_from(&key);
        let tx = self.tx.clone();
        thread::spawn(move || {
            // Sent even when it failed, so the album can be tried again later.
            let _ = tx.send(Event::NowArt(key, plex_cover_bytes(&plex, &thumb, NOW_ART_SIZE)));
        });
    }

    /// Adds songs to the end of the queue (or plays them when nothing is queued).
    fn enqueue(&mut self, ui: &MobileApp, tracks: Vec<Entry>) {
        if tracks.is_empty() {
            return;
        }
        if self.queue.is_empty() || self.current >= self.queue.len() {
            self.play_list(ui, tracks, 0);
        } else {
            self.queue.extend(tracks);
            self.shuffled = true; // a mixed queue: level songs by track
            self.publish_queue(ui);
            self.fetch_lyrics(ui);
        }
        self.queue_edited = true;
    }

    /// Puts songs right after the current one (or plays them when nothing is queued).
    fn play_next(&mut self, ui: &MobileApp, tracks: Vec<Entry>) {
        if tracks.is_empty() {
            return;
        }
        if self.queue.is_empty() || self.current >= self.queue.len() {
            self.play_list(ui, tracks, 0);
            self.queue_edited = true;
            return;
        }
        let at = self.current + 1;
        self.queue.splice(at..at, tracks);
        self.shuffled = true; // a mixed queue: level songs by track
        self.queue_changed(ui);
    }

    /// What comes after the current song changed by hand: whatever was lined up to
    /// play next is let go, unless it still is next.
    fn queue_changed(&mut self, ui: &MobileApp) {
        self.queue_edited = true;
        let upcoming = self.queue.get(self.current + 1).map(|track| track.rating_key.clone());
        if let Some((key, queued)) = self.next.clone()
            && Some(&key) != upcoming.as_ref()
        {
            if queued {
                let playing = self.playing;
                self.restart_output(playing);
            } else {
                self.next = None;
            }
        }
        self.publish_queue(ui);
    }

    fn play_list(&mut self, ui: &MobileApp, tracks: Vec<Entry>, start: usize) {
        if tracks.is_empty() {
            return;
        }
        self.queue = tracks;
        self.queue_edited = false;
        self.current = start.min(self.queue.len() - 1);
        self.start_current(ui);
    }

    /// Plays an album from `start`. A queue built by hand keeps its other songs:
    /// the album takes the current song's place. A plain album queue is replaced.
    fn play_from(&mut self, ui: &MobileApp, tracks: Vec<Entry>, start: usize) {
        if !self.queue_edited || self.current >= self.queue.len() {
            self.play_list(ui, tracks, start);
            return;
        }
        if start >= tracks.len() {
            return;
        }
        let current = self.current;
        self.queue.splice(current..current + 1, tracks);
        self.current = current + start;
        self.shuffled = true; // a mixed queue: level songs by track
        self.start_current(ui);
    }

    fn start_current(&mut self, ui: &MobileApp) {
        let Some(track) = self.queue.get(self.current).cloned() else {
            self.stop(ui);
            return;
        };
        // Trying the song (again) is a fresh start, in a jam too.
        self.jam_failed = None;
        self.generation += 1;
        self.release_audio();
        self.playing = true;
        self.next = None;
        self.last_position = 0.0;
        self.resumes = 0;
        self.resume_at = None;
        ui.set_position(0.0);
        self.publish_now_playing(ui);
        self.publish_queue(ui);
        self.publish_tracks(ui);
        self.fetch_lyrics(ui);
        self.fetch_now_art();
        self.start_scrobble(&track);
        if let Some(album) = self.albums.iter().find(|a| a.rating_key == track.parent_rating_key).cloned() {
            self.fetch_art(&album);
        }
        self.resume_at = self.start_at.take().filter(|(key, _)| *key == track.rating_key).map(|(_, at)| at);
        if self.resume_at.is_none() {
            self.start_at_clock = None;
        }
        self.loading = true;
        self.last_moved = Instant::now();
        self.warm_ahead();
        let (tx, plex, generation) = (self.tx.clone(), self.plex.clone(), self.generation);
        let cancel = self.cancel.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::Audio(generation, open_audio(plex, &track, cancel)));
        });
    }

    /// Lets go of the audio in use: stops it, and tells its download to stop
    /// waiting. A song that is waiting on a stalled connection otherwise keeps
    /// the audio thread stuck in that wait, so the next song stays silent, and
    /// closing the audio output (which waits for that thread) freezes the app.
    fn release_audio(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
    }

    /// The queued next song has started playing: update everything for it, keeping
    /// the stream as it is. If the song before it ended early (a dropout), resume
    /// that one instead.
    fn gapless_advance(&mut self, ui: &MobileApp) {
        let Some((key, _)) = self.next.take() else { return };
        let length = self.queue.get(self.current).map(|t| t.duration as f32 / 1000.0).unwrap_or(0.0);
        if self.last_position > 1.0 && self.last_position < length - 4.0 && self.resumes < 3 {
            self.resumes += 1;
            self.resume_at = Some(self.last_position);
            self.release_audio();
            self.reopen_current();
            return;
        }
        if self.queue.get(self.current + 1).is_none_or(|track| track.rating_key != key) {
            // The queue changed under it; just play what's next now.
            return self.step(ui, true);
        }
        self.current += 1;
        let Some(track) = self.queue.get(self.current).cloned() else { return };
        self.last_position = 0.0;
        self.resumes = 0;
        ui.set_position(0.0);
        ui.set_leveling_note(std::mem::take(&mut self.next_note).into());
        self.publish_now_playing(ui);
        self.publish_queue(ui);
        self.publish_tracks(ui);
        self.fetch_lyrics(ui);
        self.fetch_now_art();
        self.start_scrobble(&track);
        if let Some(album) = self.albums.iter().find(|a| a.rating_key == track.parent_rating_key).cloned() {
            self.fetch_art(&album);
        }
        self.last_moved = Instant::now();
        self.warm_ahead();
    }

    /// Preloads the next two songs into the disk cache so skipping is instant.
    fn warm_ahead(&self) {
        for offset in 1..=2 {
            if let Some(track) = self.queue.get(self.current + offset) {
                warm(&self.plex, track);
            }
        }
    }

    /// Saves the queue and position for the next launch (in the background).
    fn save_session(&mut self, position: f32) {
        self.last_session_save = Instant::now();
        if self.queue.is_empty() {
            return;
        }
        let session = Session {
            queue: self.queue.clone(),
            current: self.current,
            position,
            edited: self.queue_edited,
        };
        thread::spawn(move || write_json(data_path("session.json"), &session));
    }

    /// Rebuilds the audio output (after a call ends) and continues the song where it was.
    fn restart_output(&mut self, play: bool) {
        self.release_audio();
        self.stream = None;
        self.next = None;
        self.playing = play;
        self.resume_at = Some(self.last_position);
        self.reopen_current();
    }

    /// Opens the current song's audio again (after a dropout), keeping everything else.
    fn reopen_current(&mut self) {
        let Some(track) = self.queue.get(self.current).cloned() else { return };
        self.generation += 1;
        self.loading = true;
        let (tx, plex, generation) = (self.tx.clone(), self.plex.clone(), self.generation);
        let cancel = self.cancel.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::Audio(generation, open_audio(plex, &track, cancel)));
        });
    }

    /// Looks up lyrics for the current and next track (each only once).
    fn fetch_lyrics(&mut self, ui: &MobileApp) {
        for offset in 0..2 {
            let Some(track) = self.queue.get(self.current + offset).cloned() else { break };
            let key = track.rating_key.clone();
            if self.lyrics_cache.contains_key(&key) || !self.lyrics_pending.insert(key.clone()) {
                continue;
            }
            let (tx, online) = (self.tx.clone(), self.settings.online_lyrics);
            thread::spawn(move || {
                let _ = tx.send(Event::Lyrics(key, lyrics::find(&track, online)));
            });
        }
        self.present_lyrics(ui);
    }

    fn present_lyrics(&mut self, ui: &MobileApp) {
        let key = self.queue.get(self.current).map(|t| t.rating_key.clone()).unwrap_or_default();
        self.lyrics_key.clone_from(&key);
        let lines = self.lyrics_cache.get(&key).cloned().flatten().unwrap_or_default();
        let slots = lyrics::layout(&lines, self.lyrics_chars);
        ui.set_lyrics_synced(lines.first().is_some_and(|line| line.time.is_some()));
        ui.set_lyrics(ModelRc::new(VecModel::from(
            lines
                .iter()
                .zip(slots)
                .map(|(line, (y, height))| LyricItem {
                    text: line.text.as_str().into(),
                    time: line.time.unwrap_or(-1.0),
                    // The phone uses larger rows than the desktop's 44 px.
                    y: y * 0.8,
                    height: height * 0.8,
                })
                .collect::<Vec<_>>(),
        )));
        self.lyric_index = -1;
        ui.set_lyric_index(-1);
        ui.set_lyrics_status(if self.lyrics_pending.contains(&key) {
            "Looking for lyrics…".into()
        } else {
            "No lyrics found for this song.".into()
        });
    }

    fn stop(&mut self, ui: &MobileApp) {
        self.release_audio();
        // A song still opening shouldn't turn up afterwards.
        self.generation += 1;
        self.loading = false;
        self.resume_at = None;
        self.start_at_clock = None;
        self.playing = false;
        self.publish_now_playing(ui);
    }

    fn toggle(&mut self, ui: &MobileApp) {
        match &self.sink {
            Some(sink) if sink.is_paused() => {
                sink.play();
                self.playing = true;
            }
            Some(sink) => {
                sink.pause();
                self.playing = false;
                let position = sink.get_pos().as_secs_f32();
                self.save_session(position);
            }
            // Still opening: just change whether it plays once it's ready.
            None if self.loading => self.playing = !self.playing,
            None if !self.queue.is_empty() => return self.resume(ui),
            None => {}
        }
        ui.set_playing(self.playing);
        self.publish_system();
    }

    /// Plays the current song again after the output was let go (in the
    /// background, a call): from its saved spot, without counting as a new play
    /// for Last.fm. With no saved spot, it starts over.
    fn resume(&mut self, ui: &MobileApp) {
        let key = self.queue.get(self.current).map(|track| track.rating_key.clone());
        match self.start_at.take() {
            Some((saved, at)) if Some(&saved) == key.as_ref() => {
                self.playing = true;
                self.reopen_current();
                self.resume_at = Some(at);
                ui.set_playing(true);
                self.publish_system_at(f64::from(at));
            }
            _ => self.start_current(ui),
        }
    }

    fn seek(&mut self, seconds: f32) {
        let seconds = seconds.max(0.0);
        if let Some(sink) = self.sink.clone() {
            // A seek past what's downloaded waits for the stream, so it runs off
            // the UI thread; the app stays responsive meanwhile.
            thread::spawn(move || {
                if let Ok(at) = Duration::try_from_secs_f32(seconds) {
                    let _ = sink.try_seek(at);
                }
            });
        } else if self.loading {
            // Still opening: start there when it's ready.
            self.resume_at = Some(seconds);
        } else if let Some(track) = self.queue.get(self.current) {
            // Not opened yet (a restored session): play will start here.
            self.start_at = Some((track.rating_key.clone(), seconds));
        }
        self.last_position = seconds;
        self.publish_system_at(f64::from(seconds));
    }

    fn remote(&mut self, ui: &MobileApp, command: Remote) {
        match command {
            Remote::Play if !self.playing => self.toggle(ui),
            Remote::Pause if self.playing => self.toggle(ui),
            Remote::Play | Remote::Pause => {}
            Remote::Toggle => self.toggle(ui),
            Remote::Next => self.step(ui, true),
            Remote::Previous => self.step(ui, false),
            Remote::Seek(seconds) => {
                self.jam_dirty = true;
                self.seek(seconds as f32);
                ui.set_position(seconds as f32);
            }
            Remote::Interrupted => {
                if self.playing {
                    self.interrupted = true;
                    self.toggle(ui);
                }
            }
            Remote::InterruptionEnded(resume) => {
                #[cfg(target_os = "ios")]
                ios::start_audio_session();
                let play = resume && std::mem::take(&mut self.interrupted);
                // iOS can stop the audio output during a call; rebuild it.
                if self.sink.is_some() {
                    self.restart_output(play);
                    ui.set_playing(self.playing);
                } else if play && !self.loading && !self.queue.is_empty() {
                    // The output was let go while the call had Sonic in the background.
                    self.resume(ui);
                }
            }
            Remote::Unplugged => {
                if self.playing {
                    self.toggle(ui);
                }
            }
            Remote::MediaReset => {
                #[cfg(target_os = "ios")]
                ios::start_audio_session();
                // The old output is dead even if nothing is playing yet (a song
                // still opening would otherwise start on it, silently).
                if self.sink.is_none() {
                    self.stream = None;
                }
                if self.sink.is_some() {
                    self.restart_output(self.playing);
                    ui.set_playing(self.playing);
                }
            }
        }
    }

    /// Sonic went to the background. iOS closes background apps that use a lot of
    /// memory (reopening one then shows a frozen picture of it until it restarts),
    /// so let go of the decoded covers (they reload from disk), and when nothing is
    /// playing, of the audio output too: it's rebuilt, at the same spot, on play.
    fn enter_background(&mut self, ui: &MobileApp) {
        // iOS may close the app while it's in the background: save now.
        self.flush_saves(true);
        let keep: HashSet<String> = [self.open_album.clone()]
            .into_iter()
            .chain(self.queue.get(self.current).map(|track| track.parent_rating_key.clone()))
            .collect();
        for key in self.art.keep_only(&keep) {
            self.show_best_art(&key);
        }
        if self.playing {
            return;
        }
        self.save_session(self.last_position);
        if self.sink.is_some() {
            if let Some(track) = self.queue.get(self.current) {
                self.start_at = Some((track.rating_key.clone(), self.last_position));
            }
            self.release_audio();
        }
        self.stream = None;
        self.next = None;
        ui.set_playing(false);
    }

    fn step(&mut self, ui: &MobileApp, forward: bool) {
        if self.queue.is_empty() {
            return;
        }
        if forward {
            if self.current + 1 >= self.queue.len() {
                self.stop(ui);
                return;
            }
            self.current += 1;
        } else {
            // Like the desktop app: past halfway, start this song over; otherwise
            // go to the song before it.
            let position = self.sink.as_ref().map_or(self.last_position, |s| s.get_pos().as_secs_f32());
            let length = self.queue.get(self.current).map_or(0.0, |t| t.duration as f32 / 1000.0);
            if (length > 0.0 && position >= length / 2.0) || self.current == 0 {
                // Starting the same song over: share it with the jam.
                self.jam_dirty = true;
                if self.sink.is_some() {
                    self.seek(0.0);
                    ui.set_position(0.0);
                    return;
                }
                // Not opened yet: from the top, not from a saved spot.
                self.start_at = None;
            } else {
                self.current -= 1;
            }
        }
        self.start_current(ui);
    }

    // ---- Last.fm ----

    fn publish_lastfm(&self, ui: &MobileApp) {
        ui.set_fm_connected(self.fm_session.is_some());
        ui.set_fm_user(self.fm_session.as_ref().map(|s| s.username.as_str()).unwrap_or_default().into());
        if self.fm_session.is_some() {
            ui.set_fm_status(match self.fm_unsent.len() {
                0 => "Scrobbling is on.".into(),
                1 => "1 scrobble waiting to send.".into(),
                n => format!("{n} scrobbles waiting to send.").into(),
            });
        }
    }

    /// A new song started: tell Last.fm and start counting listening time.
    fn start_scrobble(&mut self, track: &Entry) {
        self.fm_started = Some(now_seconds());
        self.fm_listened = Duration::ZERO;
        self.fm_done = false;
        if let Some(session) = self.fm_session.clone() {
            let track = track.clone();
            thread::spawn(move || {
                let _ = session.now_playing(&track);
            });
        }
    }

    /// Scrobbles once the song has played for half its length or 4 minutes (songs
    /// over 30 seconds), right away, so nothing is lost if the app is closed.
    fn check_scrobble(&mut self) {
        let (Some(started_at), false) = (self.fm_started, self.fm_done) else { return };
        let Some(track) = self.queue.get(self.current) else { return };
        if track.duration <= 30_000 || self.fm_listened < Duration::from_millis((track.duration / 2).min(240_000)) {
            return;
        }
        self.fm_done = true;
        if self.fm_session.is_none() {
            return;
        }
        self.fm_unsent.push(Scrobble { track: track.clone(), started_at });
        self.send_scrobbles();
    }

    /// Sends waiting scrobbles in the background; failures stay queued for later.
    fn send_scrobbles(&mut self) {
        let Some(session) = self.fm_session.clone() else { return };
        if self.fm_sending || self.fm_unsent.is_empty() {
            return;
        }
        self.fm_sending = true;
        self.fm_last_retry = Instant::now();
        let batch = std::mem::take(&mut self.fm_unsent);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut unsent = Vec::new();
            let mut last_error = None;
            for chunk in batch.chunks(50) {
                let items: Vec<(Entry, u64)> = chunk.iter().map(|s| (s.track.clone(), s.started_at)).collect();
                if let Err(error) = session.scrobble_batch(&items) {
                    let message = error.to_string();
                    // Last.fm refusing tracks won't change; anything else is retried later.
                    if !message.contains("did not accept") {
                        unsent.extend(chunk.iter().cloned());
                    }
                    last_error = Some(message);
                }
            }
            let _ = tx.send(Event::FmUnsent(unsent, last_error));
        });
    }

    /// Saves the album tracks for the next run (in the background).
    fn save_tracks(&self) {
        let tracks = self.tracks.clone();
        thread::spawn(move || write_json(cache_path("tracks.json"), &tracks));
    }

    /// Writes changed album tracks and lyrics to disk: a couple of seconds after
    /// the first change (so a burst is one write), or right away with `now`.
    fn flush_saves(&mut self, now: bool) {
        const WAIT: Duration = Duration::from_secs(2);
        if self.tracks_dirty.is_some_and(|since| now || since.elapsed() >= WAIT) {
            self.tracks_dirty = None;
            self.save_tracks();
        }
        if self.lyrics_dirty.is_some_and(|since| now || since.elapsed() >= WAIT) {
            self.lyrics_dirty = None;
            let found: HashMap<String, Vec<lyrics::Line>> = self
                .lyrics_cache
                .iter()
                .filter_map(|(key, lines)| Some((key.clone(), lines.clone()?)))
                .collect();
            thread::spawn(move || write_json(cache_path("lyrics.json"), &found));
        }
    }

    fn save_unsent(&self) {
        write_json(data_path("scrobbles.json"), &self.fm_unsent);
    }

    fn receive(&mut self, ui: &MobileApp, event: Event) {
        match event {
            Event::Library(Ok((plex, mut albums))) => {
                self.failed_art.clear();
                ui.set_connecting(false);
                ui.set_signed_in(true);
                ui.set_status(format!("{} albums from Plex.", albums.len()).into());
                sort_albums(&mut albums, self.settings.sort);
                // Album tracks and loudness in the background: only what isn't saved
                // yet, or everything after a refresh. Saved for the next run.
                let (loader, wanted) = (plex.clone(), self.settings.libraries.clone());
                let all = std::mem::take(&mut self.reload_all_loudness);
                let (list, known, tx) = (albums.clone(), self.tracks.clone(), self.tx.clone());
                thread::spawn(move || {
                    write_json(cache_path("albums.json"), &list);
                    let sender = tx.clone();
                    let _ = loader.sync(&wanted, &list, &known, all, |tracks| {
                        let _ = sender.send(Event::TracksLoaded(tracks, all));
                    });
                    if let Some(path) = cache_path("loudness.json") {
                        plex::save_loudness(&path);
                    }
                });
                // A different server numbers its songs differently: drop what was
                // kept per song for the old one, so nothing plays the wrong song.
                if cache::set_server(&plex.server_id) {
                    plex::forget_loudness();
                    self.lyrics_cache.clear();
                }
                self.plex = Some(plex);
                self.start_jam();
                // Have the restored song on disk before you press play.
                if let Some(track) = self.restored.take() {
                    warm(&self.plex, &track);
                }
                // Covers that changed on Plex load again.
                let mut changed = HashSet::new();
                for album in &albums {
                    if let Some(file) = cover_file(&album.rating_key)
                        && hub::cover_outdated(&file, &album.thumb)
                    {
                        let _ = std::fs::remove_file(file);
                        self.art.forget_sharp(&album.rating_key);
                        changed.insert(album.rating_key.clone());
                    }
                }
                self.albums = albums;
                self.publish_libraries(ui);
                self.publish_albums(ui);
                self.save_covers(&changed);
            }
            Event::Library(Err(error)) => {
                ui.set_connecting(false);
                ui.set_status(format!("Plex: {error}").into());
            }
            Event::NoPlex => {
                ui.set_connecting(false);
                ui.set_status("Not signed in. Sign in with Plex in Settings to see your music.".into());
                #[cfg(not(target_os = "ios"))]
                {
                    // Desktop test runs fall back to the local music folder.
                    let tx = self.tx.clone();
                    thread::spawn(move || {
                        let _ = tx.send(Event::Local(local::scan()));
                    });
                }
            }
            #[cfg(not(target_os = "ios"))]
            Event::Local(Ok(albums)) if self.plex.is_none() && !albums.is_empty() => {
                ui.set_status(format!("{} local albums (desktop test mode).", albums.len()).into());
                self.albums = albums.iter().map(|(album, _)| album.clone()).collect();
                sort_albums(&mut self.albums, self.settings.sort);
                self.tracks = albums.into_iter().map(|(album, tracks)| (album.rating_key, tracks)).collect();
                self.publish_albums(ui);
            }
            #[cfg(not(target_os = "ios"))]
            Event::Local(_) => {}
            Event::Tracks(key, result) => {
                if key == self.open_album {
                    ui.set_tracks_loading(false);
                }
                match result {
                    Ok(tracks) => {
                        self.tracks.insert(key.clone(), tracks);
                        self.tracks_dirty.get_or_insert_with(Instant::now);
                        if key == self.open_album {
                            self.publish_tracks(ui);
                        }
                    }
                    Err(error) => ui.set_toast(format!("Couldn't load the songs: {error}").into()),
                }
            }
            Event::Art(key, art) => {
                self.pending_art.remove(&key);
                if let Some(art) = art {
                    self.failed_art.remove(&key);
                    self.store_art(ui, key, art);
                } else {
                    self.failed_art.insert(key, Instant::now());
                }
            }
            Event::SmallArt(run, key, art) => {
                if run == self.cover_run.load(Ordering::SeqCst)
                    && self.art.store_small(&key, Image::from_rgba8(art))
                    && !self.art.is_sharp(&key)
                {
                    self.show_best_art(&key);
                    if self.open_album == key {
                        ui.set_album_art(self.art.get(&key).cloned().unwrap_or_default());
                    }
                }
            }
            Event::Audio(generation, result) if generation == self.generation => match result {
                Ok((decoder, loudness)) => {
                    self.loading = false;
                    // It plays after all: share what you do with it again.
                    self.jam_failed = None;
                    // The jump to the resume spot isn't a seek to share.
                    self.jam_quiet_until = self.jam_quiet_until.max(Instant::now() + Duration::from_secs(1));
                    // A jam kept playing while this loaded: catch up by the load time.
                    if let (Some(at), Some(set_at)) = (&mut self.resume_at, self.start_at_clock.take())
                        && self.playing
                    {
                        *at += set_at.elapsed().as_secs_f32();
                    }
                    if self.stream.is_none() {
                        match OutputStreamBuilder::open_default_stream() {
                            Ok(mut stream) => {
                                stream.log_on_drop(false);
                                self.stream = Some(stream);
                            }
                            Err(error) => {
                                ui.set_toast(format!("Couldn't start the sound: {error}").into());
                                return;
                            }
                        }
                    }
                    if let Some(stream) = &self.stream {
                        let sink = Arc::new(Sink::connect_new(stream.mixer()));
                        // Desktop test runs can be silenced; there is no such switch on iOS.
                        #[cfg(not(target_os = "ios"))]
                        if std::env::var_os("SONIC_MUTE").is_some() {
                            sink.set_volume(0.0);
                        }
                        // Album gain when the next or previous song is from the same album.
                        let album = plex::album_neighbors(&self.queue, self.current);
                        let level = plex::level(loudness, album);
                        ui.set_leveling_note(plex::leveling_note(loudness, album).into());
                        sink.append(eq::Equalizer::new(decoder, self.equalizer.clone()).with_level(level));
                        let resume_at = self.resume_at.take();
                        if let Some(at) = resume_at
                            && let Ok(at) = Duration::try_from_secs_f32(at.max(0.0))
                        {
                            let resumed = sink.clone();
                            thread::spawn(move || {
                                let _ = resumed.try_seek(at);
                            });
                        }
                        if !self.playing {
                            sink.pause();
                        }
                        self.sink = Some(sink);
                        // The song really starts now; restart the lock screen clock
                        // (at the resume spot: the seek hasn't happened yet).
                        self.publish_system_at(f64::from(resume_at.unwrap_or(0.0)));
                    }
                }
                // In a jam, this phone failing isn't a reason for everyone to
                // pause or skip: wait for the jam's next song instead.
                Err(error) if self.jam.as_ref().is_some_and(jam::Jam::joined) => {
                    self.loading = false;
                    self.start_at_clock = None;
                    self.jam_failed = self.queue.get(self.current).map(|track| track.rating_key.clone());
                    ui.set_toast(format!("Can't play this song here ({error}). You'll rejoin at the next song.").into());
                    self.playing = false;
                    ui.set_playing(false);
                }
                Err(error) if is_not_found(&error) => {
                    self.loading = false;
                    // Deleted from Plex since the library was saved: move on.
                    ui.set_toast("That song isn't on Plex anymore".into());
                    if let Some(track) = self.queue.get(self.current) {
                        self.tracks.remove(&track.parent_rating_key);
                    }
                    self.step(ui, true);
                }
                Err(error) => {
                    self.loading = false;
                    self.start_at_clock = None;
                    ui.set_toast(format!("Couldn't play this song: {error}").into());
                    self.playing = false;
                    ui.set_playing(false);
                }
            },
            Event::Audio(..) => {}
            Event::Jam(jam::Message::Status(text)) => ui.set_jam_status(text.into()),
            Event::Jam(jam::Message::Snapshot(snapshot, received)) => {
                self.publish_jam(ui, &snapshot);
                if std::mem::take(&mut self.jam_join_pending) {
                    ui.set_jam_status("".into());
                    // Join was tapped before this arrived: play along if a jam is
                    // going, otherwise start it with your queue.
                    if jam_is_going(&snapshot) {
                        self.apply_jam(ui, &snapshot, received, true);
                    } else {
                        self.push_jam(ui);
                    }
                } else {
                    self.apply_jam(ui, &snapshot, received, false);
                }
                self.jam_snapshot = Some((snapshot, received));
            }
            Event::SlskSearch(generation, result) if generation == self.slsk_gen => {
                ui.set_slsk_searching(false);
                match result {
                    Ok(items) => {
                        let count = items.len();
                        let owned = self.owned();
                        self.slsk_items = items;
                        self.slsk_asked.clear();
                        let rows: Vec<SlskItem> = self
                            .slsk_items
                            .iter()
                            .enumerate()
                            .map(|(i, item)| {
                                let subtitle = if item.kind == "album" {
                                    item.artist.clone()
                                } else {
                                    [item.artist.as_str(), item.album.as_str()]
                                        .into_iter()
                                        .filter(|s| !s.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · ")
                                };
                                let meta = if item.kind == "album" {
                                    format!("{} tracks · {}", item.track_count, hub::format_size(item.size))
                                } else {
                                    hub::format_size(item.size)
                                };
                                SlskItem {
                                    index: i as i32,
                                    kind: item.kind.as_str().into(),
                                    title: item.title.as_str().into(),
                                    subtitle: subtitle.into(),
                                    quality: item.quality.as_str().into(),
                                    meta: meta.into(),
                                    cover: Image::default(),
                                    state: if owned.has(item) { "owned".into() } else { "".into() },
                                }
                            })
                            .collect();
                        self.slsk_model.set_vec(rows);
                        ui.set_slsk_status(
                            if count == 0 {
                                "Nothing found. Try fewer words or another spelling.".into()
                            } else {
                                format!("{count} album{}", if count == 1 { "" } else { "s" }).into()
                            },
                        );
                        let tx = self.tx.clone();
                        hub::load_covers(&self.slsk_items, move |i, bytes| {
                            let _ = tx.send(Event::SlskCover(generation, i, decode(&bytes, 144)));
                        });
                    }
                    Err(err) => ui.set_slsk_status(err.to_string().into()),
                }
            }
            Event::SlskSearch(..) => {}
            Event::SlskCover(generation, index, art) if generation == self.slsk_gen => {
                if let Some(art) = art
                    && let Some(mut row) = self.slsk_model.row_data(index)
                {
                    row.cover = Image::from_rgba8(art);
                    self.slsk_model.set_row_data(index, row);
                }
            }
            Event::SlskCover(..) => {}
            Event::SlskDownloadDone(generation, index, result) => {
                self.slsk_poll_gen += 1;
                let row = if generation == self.slsk_gen { self.slsk_model.row_data(index) } else { None };
                if let Some(mut row) = row {
                    row.state = if result.is_ok() { "added".into() } else { "".into() };
                    self.slsk_model.set_row_data(index, row);
                }
                match result {
                    Ok(id) => {
                        if generation == self.slsk_gen {
                            self.slsk_asked.insert(index, id);
                        }
                        self.slsk_ended.get_or_insert_default();
                        self.poll_slsk_downloads();
                    }
                    Err(err) => ui.set_toast(format!("Couldn't start the download: {err}").into()),
                }
            }
            Event::SlskDownloads(generation, result) => {
                if generation == self.slsk_poll_gen
                    && let Ok(list) = result
                {
                    self.show_downloads(ui, list);
                }
            }
            Event::SlskDownloadCover(url, art) => {
                if let Some(art) = art {
                    self.slsk_covers.insert(url, Image::from_rgba8(art));
                    self.poll_slsk_downloads();
                }
            }
            Event::SlskJob(result) => {
                self.slsk_poll_gen += 1;
                if let Err(err) = result {
                    ui.set_toast(err.to_string().into());
                }
                self.poll_slsk_downloads();
            }
            Event::Deleted(album_key, result) => match result {
                Ok(()) => {
                    self.albums.retain(|a| a.rating_key != album_key);
                    self.tracks.remove(&album_key);
                    self.art.remove(&album_key);
                    if let Some(file) = cover_file(&album_key) {
                        let _ = std::fs::remove_file(file);
                    }
                    if self.open_album == album_key {
                        self.open_album.clear();
                        ui.set_screen(0);
                    }
                    self.publish_albums(ui);
                }
                Err(err) => ui.set_toast(format!("Delete failed: {err}").into()),
            },
            Event::CoversFound(generation, result) if generation == self.cover_picker_gen => {
                ui.set_cover_picker_loading(false);
                match result {
                    Ok(choices) => {
                        let count = choices.len();
                        self.cover_choices = choices;
                        let rows: Vec<CoverChoice> = self
                            .cover_choices
                            .iter()
                            .enumerate()
                            .map(|(i, c)| CoverChoice {
                                index: i as i32,
                                title: c.title.as_str().into(),
                                artist: c.artist.as_str().into(),
                                year: c.year.as_str().into(),
                                size: format!("{} × {}", c.size, c.size).into(),
                                art: Image::default(),
                            })
                            .collect();
                        self.cover_model.set_vec(rows);
                        ui.set_cover_picker_status(
                            if count == 0 {
                                "No covers found.".into()
                            } else {
                                "Tap a cover to upload it to Plex.".into()
                            },
                        );
                        for (i, c) in self.cover_choices.iter().enumerate() {
                            let url = if c.preview.is_empty() { c.url.clone() } else { c.preview.clone() };
                            let tx = self.tx.clone();
                            thread::spawn(move || {
                                let art = hub::fetch_image_bytes(&url)
                                    .and_then(|bytes| decode(&bytes, 144));
                                let _ = tx.send(Event::CoverPreview(generation, i, art));
                            });
                        }
                    }
                    Err(err) => ui.set_cover_picker_status(err.to_string().into()),
                }
            }
            Event::CoversFound(..) => {}
            Event::CoverPreview(generation, index, art) if generation == self.cover_picker_gen => {
                if let Some(art) = art
                    && let Some(mut row) = self.cover_model.row_data(index)
                {
                    row.art = Image::from_rgba8(art);
                    self.cover_model.set_row_data(index, row);
                }
            }
            Event::CoverPreview(..) => {}
            Event::CoverApplied(album_key, result) => match result {
                Ok(bytes) => {
                    write_bytes(cover_file(&album_key), &bytes);
                    self.failed_art.remove(&album_key);
                    let size = cover_px(self.settings.columns);
                    if let Some(art) = decode(&bytes, size) {
                        self.store_art(ui, album_key, art);
                    }
                    ui.set_cover_picker_open(false);
                }
                Err(err) => ui.set_cover_picker_status(format!("Failed: {err}").into()),
            }
            Event::Next(generation, key, result) if generation == self.generation => {
                let Some((wanted, queued)) = &mut self.next else { return };
                if *wanted != key || *queued {
                    return;
                }
                match result {
                    Ok((decoder, loudness)) => {
                        if let Some(sink) = &self.sink
                            && !sink.empty()
                        {
                            let album = plex::album_neighbors(&self.queue, self.current + 1);
                            let level = plex::level(loudness, album);
                            // Queued in the same stream: it starts the moment this song ends.
                            sink.append(eq::Equalizer::new(decoder, self.equalizer.clone()).with_level(level));
                            *queued = true;
                            self.next_note = plex::leveling_note(loudness, album);
                        }
                    }
                    // Not reachable right now: it opens normally when this song ends.
                    Err(_) => {}
                }
            }
            Event::Next(..) => {}
            Event::PlayNext(Ok(tracks)) => self.play_next(ui, tracks),
            Event::PlayNext(Err(error)) => ui.set_toast(format!("Couldn't load the songs: {error}").into()),
            Event::Enqueue(result) => match result {
                Ok(tracks) => self.enqueue(ui, tracks),
                Err(error) => ui.set_toast(format!("Couldn't add: {error}").into()),
            },
            Event::TracksLoaded(tracks, replace) => {
                // Signed out while the library was still loading: it's not wanted.
                if self.plex.is_none() {
                    return;
                }
                if replace {
                    self.tracks.clear();
                }
                self.tracks.extend(tracks);
                // Fill in the open album only if it was still loading.
                if ui.get_tracks_loading() && self.tracks.contains_key(&self.open_album) {
                    ui.set_tracks_loading(false);
                    self.publish_tracks(ui);
                }
                self.tracks_dirty.get_or_insert_with(Instant::now);
            }
            Event::NowArt(key, bytes) => {
                if self.now_art_pending == key {
                    self.now_art_pending.clear();
                }
                if let Some(bytes) = bytes {
                    ios::set_artwork(&key, &bytes);
                    self.publish_system();
                }
            }
            Event::Lyrics(key, Ok(Some(lines))) => {
                self.lyrics_pending.remove(&key);
                self.lyrics_cache.insert(key.clone(), Some(lines));
                self.lyrics_dirty.get_or_insert_with(Instant::now);
                if key == self.lyrics_key {
                    self.present_lyrics(ui);
                }
            }
            Event::Lyrics(key, result) => {
                self.lyrics_pending.remove(&key);
                // A lookup that failed (offline) isn't remembered as "no lyrics":
                // it's tried again the next time the song plays.
                if result.is_ok() {
                    self.lyrics_cache.insert(key.clone(), None);
                }
                if key == self.lyrics_key {
                    self.present_lyrics(ui);
                }
            }
            Event::FmRestored(session) => {
                self.fm_session = session;
                self.publish_lastfm(ui);
                self.send_scrobbles();
            }
            Event::FmPending(generation, result) if generation == self.fm_generation => match result {
                Ok(pending) => {
                    ui.set_fm_status("Approve Sonic on the Last.fm page in Safari, then come back here.".into());
                    let (tx, generation) = (self.tx.clone(), self.fm_generation);
                    thread::spawn(move || {
                        // Wait for approval in Safari (Last.fm says "not yet" until then).
                        let deadline = Instant::now() + Duration::from_secs(300);
                        let result = loop {
                            thread::sleep(Duration::from_secs(3));
                            match pending.finish() {
                                Err(error) if error.to_string().starts_with("Approve") && Instant::now() < deadline => continue,
                                other => break other,
                            }
                        };
                        let _ = tx.send(Event::FmConnected(generation, result));
                    });
                }
                Err(error) => {
                    ui.set_fm_pending(false);
                    ui.set_fm_status(error.to_string().into());
                }
            },
            Event::FmPending(..) => {}
            Event::FmConnected(generation, result) if generation == self.fm_generation => {
                ui.set_fm_pending(false);
                match result {
                    Ok(session) => {
                        let _ = session.save();
                        self.fm_session = Some(session);
                        self.publish_lastfm(ui);
                    }
                    Err(error) => ui.set_fm_status(error.to_string().into()),
                }
            }
            Event::FmConnected(..) => {}
            Event::FmUnsent(mut unsent, error) => {
                self.fm_sending = false;
                // Keep anything queued while sending; cap at a month of heavy listening.
                unsent.append(&mut self.fm_unsent);
                unsent.truncate(2000);
                self.fm_unsent = unsent;
                self.save_unsent();
                self.publish_lastfm(ui);
                if let (Some(error), false) = (error, self.fm_unsent.is_empty()) {
                    ui.set_fm_status(format!("{} Will retry.", error.trim_end_matches('.')).into());
                }
            }
        }
    }

    /// Called a few times a second: progress, listening time, and moving on when a
    /// song ends.
    fn tick(&mut self, ui: &MobileApp) {
        let elapsed = self.last_tick.elapsed();
        self.last_tick = Instant::now();
        if self.fm_last_retry.elapsed() >= SCROBBLE_RETRY {
            self.fm_last_retry = Instant::now();
            self.send_scrobbles();
        }
        self.flush_saves(false);
        // Coming back on screen: redraw everything (iOS skips drawing in the
        // background, so the play button could look stale) and re-check the state.
        let active = ios::is_active();
        if active && !self.was_active {
            if let Some(sink) = &self.sink {
                self.playing = !sink.is_paused() && !sink.empty();
            }
            ui.set_playing(self.playing);
            ui.set_repaint(!ui.get_repaint());
            ui.window().request_redraw();
            // The jam connection may have died while suspended: catch up now.
            if let Some(jam) = &self.jam {
                jam.refresh();
            }
        }
        self.was_active = active;
        let background = ios::in_background();
        if background && !self.backgrounded {
            self.enter_background(ui);
        }
        self.backgrounded = background;
        let Some(sink) = &self.sink else { return };
        // The preloaded next song took over (gapless): move on without restarting.
        if self.next.as_ref().is_some_and(|(_, queued)| *queued) && sink.len() <= 1 && !sink.empty() {
            self.gapless_advance(ui);
            return;
        }
        if sink.empty() {
            if self.playing {
                // Ended well before its length: the stream dropped out. Reopen it
                // where it stopped instead of skipping (a few times per song).
                let length = self.queue.get(self.current).map(|t| t.duration as f32 / 1000.0).unwrap_or(0.0);
                if self.last_position > 1.0 && self.last_position < length - 4.0 && self.resumes < 3 {
                    self.resumes += 1;
                    self.resume_at = Some(self.last_position);
                    self.release_audio();
                    self.reopen_current();
                    return;
                }
                self.step(ui, true);
            }
            return;
        }
        if self.playing && !sink.is_paused() {
            self.fm_listened += elapsed.min(Duration::from_secs(1));
            self.check_scrobble();
        }
        let Some(sink) = &self.sink else { return };
        let position = sink.get_pos().as_secs_f32();
        let paused = sink.is_paused();
        self.last_position = position;
        ui.set_position(position);
        // Stall watchdog: playing but not moving for 12 seconds means the stream is
        // stuck; reopen it at the same spot.
        if (position - self.last_seen_position).abs() > 0.05 || paused || !self.playing {
            self.last_seen_position = position;
            self.last_moved = Instant::now();
        } else if self.last_moved.elapsed() > Duration::from_secs(12) && self.resumes < 3 {
            self.last_moved = Instant::now();
            self.resumes += 1;
            self.restart_output(true);
            return;
        }
        // Keep the server connection warm while playing (and notice a dead one early).
        if self.playing && self.last_ping.elapsed() > Duration::from_secs(30) {
            self.last_ping = Instant::now();
            if let Some(plex) = self.plex.clone() {
                thread::spawn(move || {
                    plex.ping();
                });
            }
        }
        if self.playing && self.last_session_save.elapsed() > Duration::from_secs(10) {
            self.save_session(position);
        }
        // A minute before the end, open the next song so it plays without a gap.
        let length = self.queue.get(self.current).map(|t| t.duration as f32 / 1000.0).unwrap_or(0.0);
        if self.next.is_none() && self.playing && length > 0.0 && position > 1.0 && length - position < 60.0
            && let Some(next) = self.queue.get(self.current + 1).cloned()
        {
            self.next = Some((next.rating_key.clone(), false));
            let (tx, plex, generation) = (self.tx.clone(), self.plex.clone(), self.generation);
            let cancel = self.cancel.clone();
            thread::spawn(move || {
                let key = next.rating_key.clone();
                let _ = tx.send(Event::Next(generation, key, open_audio(plex, &next, cancel)));
            });
        }
        if ui.get_lyrics_synced() {
            let lines = self.lyrics_cache.get(&self.lyrics_key).and_then(|lines| lines.as_deref()).unwrap_or(&[]);
            let index = lyrics::current(lines, position);
            if index != self.lyric_index {
                self.lyric_index = index;
                ui.set_lyric_index(index);
            }
        }
    }
}

fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn decode(data: &[u8], size: u32) -> Option<Art> {
    let image = image::load_from_memory(data).ok()?;
    let image = if image.width().max(image.height()) > size {
        image.resize(size, size, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let pixels = image.into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height()))
}

/// A small copy of a decoded cover.
fn shrink(art: &Art, size: u32) -> Art {
    let Some(full) = image::RgbaImage::from_raw(art.width(), art.height(), art.as_bytes().to_vec())
        .filter(|full| full.width().max(full.height()) > size)
    else {
        return art.clone();
    };
    let scale = f64::from(size) / f64::from(full.width().max(full.height()));
    let side = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
    let small = image::imageops::thumbnail(&full, side(full.width()), side(full.height()));
    SharedPixelBuffer::clone_from_slice(small.as_raw(), small.width(), small.height())
}

/// An album cover from Plex, resized by the server, still encoded.
fn plex_cover_bytes(plex: &Plex, thumb: &str, size: u32) -> Option<Vec<u8>> {
    let size = size.to_string();
    let response = plex
        .request("/photo/:/transcode")
        .ok()?
        .query(&[("url", thumb), ("width", &size), ("height", &size), ("minSize", "0"), ("upscale", "0")])
        .timeout(Duration::from_secs(8))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let mut data = Vec::new();
    response.take(4 * 1024 * 1024).read_to_end(&mut data).ok()?;
    Some(data)
}

/// Opens a song's audio and its loudness (measured ahead of time by Plex or tags):
/// from the disk cache when it's there, otherwise streamed with reconnecting.
fn open_audio(
    plex: Option<Plex>,
    track: &Entry,
    cancel: Arc<AtomicBool>,
) -> Result<(Decoder<BufReader<Box<dyn AudioInput>>>, Option<plex::Loudness>)> {
    let loudness = match &track.local_path {
        #[cfg(not(target_os = "ios"))]
        Some(path) => local::loudness(path),
        _ => plex.as_ref().and_then(|plex| plex.loudness(track)),
    };
    let (input, length, _) = stream::open_track(plex, track, cancel)?;
    let input: Box<dyn AudioInput> = Box::new(input);
    let mut decoder = Decoder::builder().with_data(BufReader::new(input)).with_seekable(true);
    if let Some(length) = length {
        decoder = decoder.with_byte_len(length);
    }
    Ok((decoder.build().context("Decoding audio")?, loudness))
}

/// Preloads a song into the disk cache in the background.
fn warm(plex: &Option<Plex>, track: &Entry) {
    if track.local_path.is_some() {
        return;
    }
    let Some(plex) = plex.clone() else { return };
    let track = track.clone();
    cache::warm(track.rating_key.clone(), move || {
        let response = plex.track_audio(&track)?;
        let length = response.content_length();
        Ok((response, length))
    });
}

/// Whether a jam is going that you can join: someone is sharing a queue. (An
/// emptied queue doesn't count: joining shouldn't clear yours.)
fn jam_is_going(snapshot: &jam::Snapshot) -> bool {
    snapshot.state.as_ref().is_some_and(|state| !state.queue.is_empty())
}

/// Whether Plex answered "not found" (the song was deleted). Only the HTTP status
/// counts: an error message that merely contains "404" (say, in a URL) doesn't.
fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status)
            == Some(reqwest::StatusCode::NOT_FOUND)
    })
}

/// Writes panics to Caches/Sonic/crash.log, to find what went wrong.
fn log_panics() {
    let Some(path) = cache_path("crash.log") else { return };
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let message = format!(
            "[{}] Sonic {} panicked: {info}\n{}\n",
            now_seconds(),
            env!("CARGO_PKG_VERSION"),
            std::backtrace::Backtrace::force_capture()
        );
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(message.as_bytes());
        }
    }));
}

fn main() -> Result<()> {
    log_panics();
    // Covers used to be in Caches, where iOS may delete them: move them once.
    if let (Some(old), Some(new)) = (cache_path("covers"), data_path("covers"))
        && old.is_dir()
        && !new.exists()
    {
        let _ = new.parent().map(std::fs::create_dir_all);
        let _ = std::fs::rename(old, new);
    }
    // Songs played or preloaded are kept here (up to 2 GB; iOS may clear it).
    if let Some(dir) = cache_path("audio") {
        cache::init(dir, 2 * 1024 * 1024 * 1024);
    }
    #[cfg(target_os = "ios")]
    ios::start_audio_session();

    let ui = MobileApp::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    let (tx, rx): (Sender<Event>, Receiver<Event>) = channel();
    let album_model = Rc::new(VecModel::default());
    let slsk_model = Rc::new(VecModel::default());
    let slsk_dl_model = Rc::new(VecModel::default());
    let cover_model = Rc::new(VecModel::default());
    ui.set_albums(ModelRc::from(album_model.clone()));
    ui.set_slsk_results(ModelRc::from(slsk_model.clone()));
    ui.set_slsk_downloads(ModelRc::from(slsk_dl_model.clone()));
    ui.set_cover_choices(ModelRc::from(cover_model.clone()));
    let settings: Settings = read_json(data_path("mobile.json")).unwrap_or_default();
    let app = Rc::new(RefCell::new(App {
        tx: tx.clone(),
        settings,
        plex: None,
        albums: Vec::new(),
        rows: Vec::new(),
        query: String::new(),
        tracks: HashMap::new(),
        open_album: String::new(),
        art: covers::Covers::new(),
        cover_run: Arc::new(AtomicU64::new(0)),
        pending_art: HashSet::new(),
        failed_art: HashMap::new(),
        queue: Vec::new(),
        current: 0,
        generation: 0,
        stream: None,
        sink: None,
        playing: false,
        equalizer: Arc::new(eq::Settings::default()),
        album_model,
        lyrics_cache: HashMap::new(),
        lyrics_pending: HashSet::new(),
        lyrics_key: String::new(),
        lyrics_chars: 22,
        lyric_index: -1,
        now_art_pending: String::new(),
        fm_session: None,
        fm_generation: 0,
        fm_started: None,
        fm_listened: Duration::ZERO,
        fm_done: false,
        fm_unsent: read_json(data_path("scrobbles.json")).unwrap_or_default(),
        fm_sending: false,
        fm_last_retry: Instant::now(),
        last_tick: Instant::now(),
        shuffled: false,
        queue_edited: false,
        next: None,
        next_note: String::new(),
        reload_all_loudness: false,
        last_position: 0.0,
        resumes: 0,
        resume_at: None,
        was_active: true,
        backgrounded: false,
        last_moved: Instant::now(),
        last_seen_position: 0.0,
        last_ping: Instant::now(),
        last_session_save: Instant::now(),
        start_at: None,
        interrupted: false,
        restored: None,
        jam: None,
        jam_snapshot: None,
        jam_sig: (Vec::new(), 0, false),
        jam_seen: (0.0, Instant::now(), false),
        jam_quiet_until: Instant::now(),
        jam_failed: None,
        jam_dirty: false,
        jam_join_pending: false,
        jam_drift_checked: Instant::now(),
        jam_pushed_at: Instant::now(),
        start_at_clock: None,
        loading: false,
        cancel: Arc::new(AtomicBool::new(false)),
        tracks_dirty: None,
        lyrics_dirty: None,
        slsk_gen: 0,
        slsk_items: Vec::new(),
        slsk_poll_at: Instant::now() - Duration::from_secs(25),
        slsk_poll_gen: 0,
        slsk_asked: HashMap::new(),
        slsk_active: 0,
        slsk_looking: false,
        slsk_ended: None,
        slsk_dl_ids: Vec::new(),
        slsk_covers: HashMap::new(),
        slsk_covers_pending: HashSet::new(),
        slsk_model,
        slsk_dl_model,
        pending_delete: None,
        cover_picker_gen: 0,
        cover_picker_album: String::new(),
        cover_choices: Vec::new(),
        cover_model,
    }));
    {
        let mut app = app.borrow_mut();
        app.publish_settings(&ui);
        app.apply_audio_settings();
        ui.set_plex_address(app.settings.server_address.as_str().into());
        let _ = plex::set_manual_address(&app.settings.server_address);
        if let Some(path) = cache_path("loudness.json") {
            thread::spawn(move || plex::restore_loudness(&path));
        }
        if let Some(saved) = read_json::<HashMap<String, Vec<lyrics::Line>>>(cache_path("lyrics.json")) {
            app.lyrics_cache.extend(saved.into_iter().map(|(key, lines)| (key, Some(lines))));
        }
        if let Some(tracks) = read_json::<HashMap<String, Vec<Entry>>>(cache_path("tracks.json")) {
            app.tracks = tracks;
        }
        // Show the last known library straight away while Plex refreshes it.
        if let Some(albums) = read_json::<Vec<Entry>>(cache_path("albums.json")) {
            app.albums = albums;
            let sort = app.settings.sort;
            sort_albums(&mut app.albums, sort);
            app.publish_albums(&ui);
            let screenful = app.settings.columns.clamp(2, 4) as usize * 6;
            app.load_saved_art(&ui, screenful);
            app.save_covers(&HashSet::new());
        }
        // Where you left off: the queue is back, paused, and play resumes at the spot.
        if let Some(session) = read_json::<Session>(data_path("session.json"))
            && session.current < session.queue.len()
        {
            app.queue = session.queue;
            app.queue_edited = session.edited;
            app.current = session.current;
            app.start_at = Some((app.queue[app.current].rating_key.clone(), session.position));
            app.playing = false;
            app.publish_now_playing(&ui);
            app.publish_queue(&ui);
            ui.set_position(session.position);
            let track = app.queue[app.current].clone();
            if let Some(album) = app.albums.iter().find(|a| a.rating_key == track.parent_rating_key).cloned() {
                app.fetch_art(&album);
            }
            app.restored = Some(track);
            // Lyrics are ready on the player before you press play.
            app.fetch_lyrics(&ui);
        }
    }

    macro_rules! on {
        ($setter:ident, |$app:ident, $ui:ident $(, $arg:ident)*| $body:block) => {{
            let (app, weak) = (app.clone(), ui.as_weak());
            ui.$setter(move |$($arg),*| {
                let Some($ui) = weak.upgrade() else { return };
                #[allow(unused_mut)]
                let Ok(mut $app) = app.try_borrow_mut() else { return };
                $body
            });
        }};
    }

    on!(on_open_album, |app, ui, key| { app.open_album(&ui, key.as_str()); });
    on!(on_request_art, |app, ui, first, rows| {
        let _ = &ui;
        app.request_art(first.max(0) as usize, rows.max(1) as usize);
    });
    on!(on_search, |app, ui, query| {
        if app.query != query.as_str() {
            app.query = query.to_string();
            app.publish_rows(&ui);
        }
    });
    on!(on_play_album, |app, ui, shuffle| {
        let mut tracks = app.tracks.get(&app.open_album).cloned().unwrap_or_default();
        if shuffle {
            fastrand::shuffle(&mut tracks);
        }
        app.shuffled = shuffle;
        app.play_list(&ui, tracks, 0);
    });
    on!(on_play_track, |app, ui, index| {
        let tracks = app.tracks.get(&app.open_album).cloned().unwrap_or_default();
        app.shuffled = false;
        app.play_from(&ui, tracks, index.max(0) as usize);
    });
    on!(on_play_queue, |app, ui, row| {
        let index = app.current + row.max(0) as usize;
        if index >= app.queue.len() {
            return;
        }
        // The playing song itself: play/pause rather than start it over.
        if index == app.current && (app.sink.is_some() || app.loading) {
            app.toggle(&ui);
            return;
        }
        app.current = index;
        app.start_current(&ui);
    });
    on!(on_remove_queue, |app, ui, row| {
        let index = app.current + row.max(0) as usize;
        if index != app.current && index < app.queue.len() {
            let removed = app.queue.remove(index);
            app.queue_edited = true;
            // It was already lined up to play next: line up the new next song.
            if let Some((key, queued)) = app.next.clone()
                && key == removed.rating_key
            {
                if queued {
                    let playing = app.playing;
                    app.restart_output(playing);
                } else {
                    app.next = None;
                }
            }
            app.publish_queue(&ui);
        }
    });
    on!(on_toggle_play, |app, ui| { app.toggle(&ui); });
    on!(on_seek, |app, ui, seconds| {
        // Your own seek: share it with the jam.
        app.jam_dirty = true;
        app.seek(seconds);
        ui.set_position(seconds);
    });
    on!(on_lyrics_layout, |app, ui, chars| {
        let chars = chars.max(8) as usize;
        if chars != app.lyrics_chars {
            app.lyrics_chars = chars;
            app.present_lyrics(&ui);
        }
    });
    on!(on_next, |app, ui| { app.step(&ui, true); });
    on!(on_previous, |app, ui| { app.step(&ui, false); });
    on!(on_sign_in, |app, ui| {
        ui.set_connecting(true);
        ui.set_status("Approve Sonic in Safari, then come back here.".into());
        let (tx, wanted) = (app.tx.clone(), app.settings.libraries.clone());
        thread::spawn(move || {
            let result = Plex::sign_in().and_then(|plex| Ok((plex.clone(), plex.albums(&wanted)?)));
            let _ = tx.send(Event::Library(result));
        });
    });
    on!(on_sign_out, |app, ui| {
        // Leave the jam first, so clearing the queue here doesn't clear it for
        // everyone (and a different account gets its own jam).
        app.end_jam(&ui);
        let _ = Plex::forget();
        app.stop(&ui);
        app.plex = None;
        app.albums.clear();
        app.tracks.clear();
        app.tracks_dirty = None;
        app.queue.clear();
        app.current = 0;
        app.start_at = None;
        app.restored = None;
        app.next = None;
        app.art.clear();
        app.cover_run.fetch_add(1, Ordering::SeqCst);
        // Another account's songs have other numbers: don't bring this queue or
        // these covers back for it.
        for name in ["albums.json", "tracks.json", "loudness.json", "library-stamp"] {
            if let Some(path) = cache_path(name) {
                let _ = std::fs::remove_file(path);
            }
        }
        if let Some(path) = data_path("session.json") {
            let _ = std::fs::remove_file(path);
        }
        if let Some(covers) = data_path("covers") {
            let _ = std::fs::remove_dir_all(covers);
        }
        app.publish_albums(&ui);
        app.publish_libraries(&ui);
        app.publish_queue(&ui);
        app.publish_now_playing(&ui);
        ui.set_signed_in(false);
        ui.set_status("Signed out. Sign in with Plex to see your music.".into());
    });
    on!(on_toggle_library, |app, ui, index| {
        let Some(plex) = app.plex.clone() else { return };
        let Some((key, _)) = plex.sections.get(index.max(0) as usize).cloned() else { return };
        let mut chosen = plex.chosen_sections(&app.settings.libraries);
        if let Some(at) = chosen.iter().position(|k| *k == key) {
            if chosen.len() == 1 {
                ui.set_toast("Keep at least one music library selected".into());
                return;
            }
            chosen.remove(at);
        } else {
            chosen.push(key);
        }
        app.settings.libraries = if chosen.len() == plex.sections.len() { Vec::new() } else { chosen };
        app.save_settings();
        app.publish_libraries(&ui);
        app.reload_plex(&ui);
    });
    on!(on_apply_plex_address, |app, ui, address| {
        if let Err(error) = plex::set_manual_address(&address) {
            ui.set_status(error.to_string().into());
            return;
        }
        app.settings.server_address = address.trim().to_owned();
        app.save_settings();
        ui.set_plex_address(address.trim().into());
        ui.set_connecting(true);
        ui.set_status("Connecting…".into());
        let (tx, plex, wanted) = (app.tx.clone(), app.plex.clone(), app.settings.libraries.clone());
        thread::spawn(move || {
            let event = match plex {
                Some(plex) => Event::Library(
                    plex.refresh_connection().and_then(|plex| Ok((plex.clone(), plex.albums(&wanted)?))),
                ),
                None => match Plex::restore() {
                    Ok(Some(plex)) => Event::Library(plex.albums(&wanted).map(|albums| (plex, albums))),
                    Ok(None) => Event::NoPlex,
                    Err(error) => Event::Library(Err(error)),
                },
            };
            let _ = tx.send(event);
        });
    });
    on!(on_add_album_to_queue, |app, ui, key| {
        if let Some(tracks) = app.tracks.get(key.as_str()).cloned() {
            app.enqueue(&ui, tracks);
            return;
        }
        let Some(album) = app.albums.iter().find(|album| album.rating_key == key.as_str()).cloned() else { return };
        let (tx, plex) = (app.tx.clone(), app.plex.clone());
        thread::spawn(move || {
            let result = plex.context("Plex is disconnected").and_then(|plex| plex.tracks(&album));
            let _ = tx.send(Event::Enqueue(result));
        });
    });
    on!(on_add_track_to_queue, |app, ui, index| {
        let track = app.tracks.get(&app.open_album).and_then(|tracks| tracks.get(index.max(0) as usize)).cloned();
        if let Some(track) = track {
            app.enqueue(&ui, vec![track]);
        }
    });
    on!(on_play_next, |app, ui, key, index| {
        // An album (index -1), or one song of it.
        let pick = move |tracks: Vec<Entry>| match usize::try_from(index) {
            Ok(index) => tracks.into_iter().skip(index).take(1).collect(),
            Err(_) => tracks,
        };
        if let Some(tracks) = app.tracks.get(key.as_str()).cloned() {
            app.play_next(&ui, pick(tracks));
            return;
        }
        let Some(album) = app.albums.iter().find(|album| album.rating_key == key.as_str()).cloned() else { return };
        let (tx, plex) = (app.tx.clone(), app.plex.clone());
        thread::spawn(move || {
            let result = plex.context("Plex is disconnected").and_then(|plex| plex.tracks(&album));
            let _ = tx.send(Event::PlayNext(result.map(pick)));
        });
    });
    on!(on_clear_queue, |app, ui| {
        let keep = app.current + 1;
        app.queue.truncate(keep);
        app.queue_changed(&ui);
    });
    on!(on_shuffle_queue, |app, ui| {
        let from = app.current + 1;
        if let Some(rest) = app.queue.get_mut(from..) {
            fastrand::shuffle(rest);
        }
        app.shuffled = true;
        app.queue_changed(&ui);
    });
    on!(on_jam_toggle, |app, ui| {
        let Some(jam) = app.jam.clone() else {
            ui.set_toast("Sign in to Plex first".into());
            return;
        };
        if jam.joined() {
            jam.leave();
            ui.set_jam_joined(false);
            app.jam_join_pending = false;
            app.jam_failed = None;
            ui.set_jam_status("".into());
            return;
        }
        jam.join();
        ui.set_jam_joined(true);
        // Join what's playing in the jam, or start it with your queue. Before the
        // first look at the jam, wait for it rather than overwrite it.
        match app.jam_snapshot.clone() {
            Some((snapshot, received)) if jam_is_going(&snapshot) => app.apply_jam(&ui, &snapshot, received, true),
            Some(_) => app.push_jam(&ui),
            None => {
                app.jam_join_pending = true;
                ui.set_jam_status("Joining…".into());
            }
        }
    });
    on!(on_jam_save, |app, ui, name, server| {
        let server = server.trim().to_owned();
        let server_changed = app.settings.jam_server != server;
        app.settings.jam_name = name.trim().chars().take(40).collect();
        app.settings.jam_server = server;
        app.save_settings();
        app.publish_settings(&ui);
        if server_changed {
            app.end_jam(&ui);
            app.start_jam();
        } else if let Some(jam) = &app.jam {
            jam.set_me(jam_name(&app.settings.jam_name), app.settings.jam_avatar.clone());
        }
    });
    // Hold an album: use its cover as your jam picture.
    on!(on_use_cover_as_avatar, |app, ui, key| {
        let Some(avatar) = cover_file(key.as_str())
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| jam::avatar_from_image(&bytes))
        else {
            ui.set_toast("That cover hasn't loaded yet".into());
            return;
        };
        app.settings.jam_avatar = avatar;
        app.save_settings();
        app.publish_settings(&ui);
        if let Some(jam) = &app.jam {
            jam.set_me(jam_name(&app.settings.jam_name), app.settings.jam_avatar.clone());
        }
    });
    on!(on_open_playing_album, |app, ui| {
        let Some(key) = app.queue.get(app.current).map(|track| track.parent_rating_key.clone()) else { return };
        app.open_album(&ui, &key);
    });
    on!(on_slsk_search, |app, ui, query| {
        let query = query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let Some(plex) = app.plex.clone() else {
            ui.set_slsk_status("Sign in to Plex first.".into());
            return;
        };
        let candidates = app.hub_candidates();
        if candidates.is_empty() {
            ui.set_slsk_status("Set your jam server address in Settings first.".into());
            return;
        }
        app.slsk_gen += 1;
        let generation = app.slsk_gen;
        ui.set_slsk_searching(true);
        ui.set_slsk_status("Searching Soulseek…".into());
        let token = plex.account_token();
        let tx = app.tx.clone();
        thread::spawn(move || {
            let result = hub::search(&candidates, &token, &query);
            let _ = tx.send(Event::SlskSearch(generation, result));
        });
    });
    on!(on_slsk_download, |app, ui, index| {
        let index = index as usize;
        let Some(item) = app.slsk_items.get(index).cloned() else { return };
        let Some(plex) = app.plex.clone() else {
            ui.set_toast("Sign in to Plex first".into());
            return;
        };
        if let Some(mut row) = app.slsk_model.row_data(index) {
            row.state = "busy".into();
            app.slsk_model.set_row_data(index, row);
        }
        let candidates = app.hub_candidates();
        let token = plex.account_token();
        let (tx, generation) = (app.tx.clone(), app.slsk_gen);
        thread::spawn(move || {
            let result = hub::download(&candidates, &token, &item);
            let _ = tx.send(Event::SlskDownloadDone(generation, index, result));
        });
    });
    on!(on_slsk_job, |app, _ui, id, action| {
        let Some(plex) = app.plex.clone() else { return };
        let (candidates, token, tx) = (app.hub_candidates(), plex.account_token(), app.tx.clone());
        thread::spawn(move || {
            let _ = tx.send(Event::SlskJob(hub::job_action(&candidates, &token, &id, &action)));
        });
    });
    on!(on_slsk_refresh_downloads, |app, _ui| {
        app.poll_slsk_downloads();
    });
    on!(on_ask_delete_album, |app, ui, key| {
        let Some(album) = app.albums.iter().find(|a| a.rating_key == key.as_str()).cloned() else { return };
        if album.local_path.is_some() {
            ui.set_toast("Local files can't be deleted here".into());
            return;
        }
        app.pending_delete = Some(album.rating_key);
        ui.set_delete_title(album.title.into());
        ui.set_delete_open(true);
    });
    on!(on_confirm_delete, |app, ui| {
        let Some(album_key) = app.pending_delete.take() else { return };
        let Some(plex) = app.plex.clone() else {
            ui.set_toast("Sign in to Plex first".into());
            return;
        };
        let tx = app.tx.clone();
        thread::spawn(move || {
            let result = plex.delete_item(&album_key);
            let _ = tx.send(Event::Deleted(album_key, result));
        });
    });
    on!(on_open_cover_picker, |app, ui, key| {
        let Some(album) = app.albums.iter().find(|a| a.rating_key == key.as_str()).cloned() else { return };
        if album.local_path.is_some() {
            ui.set_toast("Cover replacement is for Plex albums".into());
            return;
        }
        let token = app.plex.as_ref().map(Plex::account_token).unwrap_or_default();
        let candidates = app.hub_candidates();
        app.cover_picker_gen += 1;
        let generation = app.cover_picker_gen;
        app.cover_picker_album = album.rating_key;
        app.cover_choices.clear();
        app.cover_model.set_vec(Vec::new());
        ui.set_cover_picker_title(album.title.as_str().into());
        ui.set_cover_picker_status("".into());
        ui.set_cover_picker_loading(true);
        ui.set_cover_picker_open(true);
        let tx = app.tx.clone();
        thread::spawn(move || {
            let result = hub::search_covers(&candidates, &token, &album.parent_title, &album.title);
            let _ = tx.send(Event::CoversFound(generation, result));
        });
    });
    on!(on_pick_cover, |app, ui, index| {
        let Some(choice) = app.cover_choices.get(index as usize).cloned() else { return };
        let Some(plex) = app.plex.clone() else {
            ui.set_cover_picker_status("Sign in to Plex first.".into());
            return;
        };
        let album_key = app.cover_picker_album.clone();
        ui.set_cover_picker_status("Uploading cover to Plex…".into());
        let tx = app.tx.clone();
        thread::spawn(move || {
            let result = plex.set_poster(&album_key, &choice.url);
            let _ = tx.send(Event::CoverApplied(album_key, result));
        });
    });
    // Pull down on the library: reload albums, songs and loudness from Plex.
    on!(on_refresh_library, |app, ui| {
        if ui.get_connecting() || app.plex.is_none() {
            return;
        }
        app.reload_all_loudness = true;
        app.reload_plex(&ui);
    });
    on!(on_set_columns, |app, ui, columns| {
        app.settings.columns = columns.clamp(2, 4) as u32;
        app.save_settings();
        // Covers are decoded at a size for the column count; reload them.
        app.art.keep_only(&HashSet::new());
        app.pending_art.clear();
        app.publish_albums(&ui);
        app.publish_rows(&ui);
    });
    on!(on_set_sort, |app, ui, sort| {
        app.settings.sort = sort.clamp(0, 3) as u32;
        app.save_settings();
        let sort = app.settings.sort;
        sort_albums(&mut app.albums, sort);
        ui.set_sort(sort as i32);
        app.publish_albums(&ui);
    });
    on!(on_set_eq, |app, ui, preset| {
        app.settings.eq_preset = (preset.max(0) as usize).min(eq::PRESETS.len() - 1);
        app.save_settings();
        app.apply_audio_settings();
        app.publish_settings(&ui);
    });
    on!(on_toggle_normalizer, |app, ui| {
        app.settings.normalizer = !app.settings.normalizer;
        app.save_settings();
        app.apply_audio_settings();
        app.publish_settings(&ui);
    });
    on!(on_toggle_online_lyrics, |app, ui| {
        app.settings.online_lyrics = !app.settings.online_lyrics;
        app.save_settings();
        app.publish_settings(&ui);
    });
    on!(on_open_link, |app, ui, url| {
        let _ = (&app, &ui);
        ios::open_url(url.as_str());
    });
    on!(on_fm_connect, |app, ui, key, secret| {
        app.fm_generation += 1;
        ui.set_fm_pending(true);
        ui.set_fm_status("Opening Last.fm in Safari…".into());
        let (tx, generation) = (app.tx.clone(), app.fm_generation);
        let (key, secret) = (key.to_string(), secret.to_string());
        thread::spawn(move || {
            let _ = tx.send(Event::FmPending(generation, lastfm::ClientKeys::authorize(key, secret)));
        });
    });
    on!(on_fm_cancel, |app, ui| {
        app.fm_generation += 1;
        ui.set_fm_pending(false);
        ui.set_fm_status("".into());
    });
    on!(on_fm_disconnect, |app, ui| {
        let _ = lastfm::Session::forget();
        app.fm_generation += 1;
        app.fm_session = None;
        app.fm_unsent.clear();
        app.save_unsent();
        app.publish_lastfm(&ui);
        ui.set_fm_status("".into());
    });

    // Restore the saved Plex and Last.fm sign-ins in the background.
    ui.set_connecting(true);
    {
        let (plex_tx, wanted) = (tx.clone(), app.borrow().settings.libraries.clone());
        thread::spawn(move || {
            let tx = plex_tx;
            let event = match Plex::restore() {
                Ok(Some(plex)) => {
                    let stamp = plex.library_stamp(&wanted);
                    let saved = std::fs::read_to_string(cache_path("library-stamp").unwrap_or_default()).ok();
                    let cached = read_json::<Vec<Entry>>(cache_path("albums.json"));
                    match (stamp, cached) {
                        (Some(stamp), Some(albums)) if saved.as_deref() == Some(stamp.as_str()) => {
                            Event::Library(Ok((plex, albums)))
                        }
                        (stamp, _) => {
                            let result = plex.albums(&wanted);
                            if let (Ok(_), Some(stamp)) = (&result, stamp) {
                                write_bytes(cache_path("library-stamp"), stamp.as_bytes());
                            }
                            Event::Library(result.map(|albums| (plex, albums)))
                        }
                    }
                }
                Ok(None) => Event::NoPlex,
                Err(error) => Event::Library(Err(error)),
            };
            let _ = tx.send(event);
        });
        let tx = tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::FmRestored(lastfm::Session::restore().ok().flatten()));
        });
    }

    let timer = Timer::default();
    {
        let (app, weak) = (app.clone(), ui.as_weak());
        let mut started = false;
        timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut app) = app.try_borrow_mut() else { return };
            if !started {
                // The app object exists once the event loop runs.
                started = true;
                ios::start_remote_commands();
                ios::watch_audio_session();
            }
            ios::open_pending();
            for command in ios::take_commands() {
                app.remote(&ui, command);
            }
            for event in rx.try_iter().take(16) {
                app.receive(&ui, event);
            }
            app.tick(&ui);
            app.jam_tick(&ui);
            // Downloads: closely while you look at them, now and then while one is going,
            // and once after connecting to pick up what's still running.
            let every = match (ui.get_screen() == 5, app.slsk_active > 0) {
                (true, true) => 2,
                (true, false) => 4,
                (false, true) => 8,
                (false, false) if app.slsk_looking => 60,
                (false, false) if app.slsk_ended.is_none() => 30,
                _ => u64::MAX,
            };
            if app.was_active && app.slsk_poll_at.elapsed() >= Duration::from_secs(every) {
                app.poll_slsk_downloads();
            }
        });
    }
    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod shots;
