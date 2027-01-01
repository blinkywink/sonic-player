#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cache;
mod credentials;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod taskbar;
mod discord;
mod eq;
mod hub;
mod jam;
mod lastfm;
mod library;
mod local;
mod lyrics;
mod media;
mod plex;
mod prebuffer;
mod stream;
mod update;

use anyhow::{Context, Result};
use library::{LibraryData, PlaybackSnapshot, Playlist, Preferences};
use plex::{Entry, Plex};
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink, Source};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

slint::include_modules!();

type Art = SharedPixelBuffer<Rgba8Pixel>;
trait AudioInput: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> AudioInput for T {}
struct Audio {
    /// Decoded ahead on its own thread; see `prebuffer`.
    decoder: prebuffer::Prebuffer,
    download: Option<stream::DownloadStatus>,
    /// Measured ahead of time, so leveling is right from the first note.
    loudness: Option<plex::Loudness>,
}


enum Event {
    Library(Result<(Plex, Vec<Entry>)>),
    NoSavedPlex,
    PlexConnection(Result<Plex>),
    LocalLibrary(u64, Result<Vec<(Entry, Vec<Entry>)>>),
    FmPending(u64, Result<lastfm::Pending>),
    FmConnected(u64, Result<lastfm::Session>),
    FmError(u64, String),
    FmTest(u64, Result<()>),
    Tracks(u64, String, Result<Vec<Entry>>),
    AlbumAction(u64, String, i32, i32, Result<Vec<Entry>>),
    Artwork(u64, String, Option<Art>),
    PlayingArt(u64, Option<Art>),
    Audio(u64, Result<Audio>),
    SeekFinished(u64, Option<String>),
    Prefetched(u64, Result<Audio>),
    /// A song's lyrics; an error means the lookup itself failed (offline).
    Lyrics(String, Result<Option<Vec<lyrics::Line>>>),
    /// The system default output device and every output device, by name.
    AudioDevices(Option<String>, Vec<String>),
    /// Listen along: the jam changed, or its connection did.
    Jam(jam::Message),
    /// Album tracks loaded in bulk (replacing all Plex ones after a refresh).
    TracksLoaded(u64, HashMap<String, Vec<Entry>>, bool),
    /// High-res cover for the selected album in the sidebar.
    SelectedArt(u64, String, Option<Art>),
    /// Soulseek search results, cover thumbnails, queue result, and download progress.
    SlskSearch(u64, Result<Vec<hub::SlskResult>>),
    SlskCover(u64, usize, Option<Art>),
    /// A download was asked for (search generation, result index, its id).
    SlskDownloadDone(u64, usize, Result<String>),
    SlskDownloads(u64, Result<Vec<hub::SlskDownload>>),
    SlskDownloadCover(String, Option<Art>),
    /// A download was cancelled, retried or cleared.
    SlskJob(Result<()>),
    /// Result of deleting an album or track from Plex.
    Deleted(String, Option<String>, Result<()>),
    /// High-res cover search results, previews, and upload result.
    CoversFound(u64, Result<Vec<hub::CoverCandidate>>),
    CoverPreview(u64, usize, Option<Art>),
    CoverApplied(String, Result<Vec<u8>>),
}

struct Prefetch {
    id: u64,
    key: String,
    cancel: Arc<AtomicBool>,
    audio: Option<Audio>,
    playback_generation: Option<u64>,
}

struct Handoff {
    track: Entry,
    started: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    download: Option<stream::DownloadStatus>,
    duration: Option<Duration>,
    skip_requested: bool,
}

struct Player {
    sink: Arc<Sink>,
    download: Option<stream::DownloadStatus>,
    _stream: OutputStream,
}

struct State {
    /// Track and position restored from the last session; used once, on its first play.
    resume: Option<(String, f32)>,
    /// Output device the player is open on, the system default, and all devices.
    output_device: Option<String>,
    default_device: Option<String>,
    audio_devices: Vec<String>,
    /// Pause as soon as the song restarts (moving to a new output while paused).
    pause_after_start: bool,
    /// Track cache needs saving; when it was last saved.
    tracks_dirty: bool,
    last_tracks_save: Instant,
    /// When the window was hidden, and the hide whose memory was already freed.
    hidden_since: Option<Instant>,
    memory_trimmed_at: Option<Instant>,
    /// What volume leveling applies to the playing song (shown in Settings).
    leveling_note: String,
    /// The album whose cover the player is showing (to keep it within an album).
    art_album: String,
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
    /// When a jam position in `resume` was worked out, so a slow load catches up.
    resume_clock: Option<Instant>,
    /// Songs skipped in a row because Plex no longer has them.
    missing_skips: usize,
    /// The last song finished with nothing after it.
    queue_ended: bool,
    /// The next library load re-fetches every track's loudness (after Refresh).
    reload_all_loudness: bool,
    /// Stall watchdog: when playback last moved, and where it was.
    last_moved: Instant,
    last_seen_position: f32,
    stall_restarts: u32,
    /// Last keep-alive ping to the server while playing.
    last_ping: Instant,
    /// Page shown on the previous tick, to refresh views when the user arrives on them.
    last_page: i32,
    /// Playlist cover mosaics, keyed by the album art keys they were built from.
    mosaics: RefCell<HashMap<Vec<String>, Image>>,
    theme_fade: ThemeFade,
    /// Rating key of the track whose lyrics are shown, its lines and the highlighted row.
    lyrics_key: String,
    lyrics: Vec<lyrics::Line>,
    lyrics_cache: HashMap<String, Option<Vec<lyrics::Line>>>,
    /// Lookups in flight, so the current and the preloaded next track are fetched once.
    lyrics_pending: HashSet<String>,
    /// Songs whose lookup failed: tried again the next time they play.
    lyrics_failed: HashSet<String>,
    lyrics_chars: usize,
    lyric_index: i32,
    plex: Option<Plex>,
    data: LibraryData,
    equalizer: Arc<eq::Settings>,
    eq_gains: [f32; 20],
    eq_preamp: f32,
    can_save: bool,
    art_theme: Option<[u8; 3]>,
    fm_generation: u64,
    fm_busy: bool,
    fm_pending: Option<lastfm::Pending>,
    fm_session: Option<lastfm::Session>,
    listened: Duration,
    started_at: Option<u64>,
    last_tick: Instant,
    last_save: Instant,
    playback_restored: bool,
    /// Where the window is, to open it there next time.
    window: Option<library::WindowPlace>,
    was_playing: bool,
    query: String,
    albums: Vec<Entry>,
    plex_albums: Vec<Entry>,
    local_albums: Vec<(Entry, Vec<Entry>)>,
    local_scan: u64,
    album_sort: i32,
    album_group: i32,
    album_columns: usize,
    album_rows: Rc<VecModel<AlbumRow>>,
    local_only: bool,
    loaded_tracks: HashMap<String, Vec<Entry>>,
    tracks_pending: HashSet<String>,
    songs: Rc<VecModel<SongHit>>,
    lookup: HashMap<String, usize>,
    visible: Vec<usize>,
    album_model: Rc<VecModel<Album>>,
    artwork: HashMap<String, Image>,
    pending_art: HashSet<String>,
    cache_generation: u64,
    missing_art: HashSet<String>,
    track_art_changed: bool,
    tracks: Vec<Entry>,
    queue: Vec<Entry>,
    current: usize,
    /// The queue was changed by hand (songs added, moved or removed, or it came
    /// from a jam). Until then it's just the album or playlist that was played,
    /// and playing a song from somewhere else replaces it instead of keeping it.
    queue_edited: bool,
    original_order: Vec<String>,
    history: Vec<Entry>,
    history_cursor: Option<usize>,
    shuffled: bool,
    repeat_mode: i32,
    loading: bool,
    muted: bool,
    generation: u64,
    seeking: bool,
    pending_seek: Option<Duration>,
    cancel_audio: Arc<AtomicBool>,
    prefetch: Option<Prefetch>,
    prefetch_id: u64,
    /// The last song that couldn't be preloaded (its key) and when, so it isn't
    /// tried again on every tick.
    prefetch_failed: Option<(String, Instant)>,
    /// Albums whose covers are on screen now; these are never dropped from memory.
    on_screen: HashSet<String>,
    handoff: Option<Handoff>,
    player: Option<Player>,
    volume: f32,
    /// Soulseek / Add music screen state.
    slsk_gen: u64,
    slsk_items: Vec<hub::SlskResult>,
    slsk_poll_at: Instant,
    /// Lists asked for before the last change are out of date and skipped.
    slsk_poll_gen: u64,
    /// Search results you pressed Get on, and their downloads.
    slsk_asked: HashMap<usize, String>,
    slsk_active: usize,
    /// Downloads already known to have ended (None before the first list).
    slsk_ended: Option<HashSet<String>>,
    slsk_dl_ids: Vec<String>,
    slsk_covers: HashMap<String, Image>,
    slsk_covers_pending: HashSet<String>,
    slsk_model: Rc<VecModel<SlskItem>>,
    slsk_dl_model: Rc<VecModel<SlskDownloadItem>>,
    /// Delete confirmation target: (album_key, optional track_key, title).
    pending_delete: Option<(String, Option<String>, String)>,
    /// High-res cover picker state.
    cover_picker_gen: u64,
    cover_picker_album: String,
    cover_choices: Vec<hub::CoverCandidate>,
    cover_model: Rc<VecModel<CoverChoice>>,
}

impl State {
    fn filter(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        self.query = query.clone();
        let parts = query
            .split(search_separator)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        let mut songs = Vec::new();
        let mut visible = Vec::new();
        for (index, album) in self.albums.iter().enumerate() {
            if self.local_only && !album.rating_key.starts_with("local-album:") {
                continue;
            }
            let album_description = format!("{} {}", album.title, album.parent_title);
            if parts.is_empty()
                || library_matches(&parts, &format!("{album_description} {}", album.year))
            {
                visible.push(index);
            }
            if !parts.is_empty()
                && let Some(tracks) = self.loaded_tracks.get(&album.rating_key)
            {
                for (track_index, track) in tracks.iter().enumerate() {
                    if library_matches(&parts, &format!("{} {album_description}", track.title)) {
                        songs.push(SongHit {
                            album_key: album.rating_key.as_str().into(),
                            track_index: track_index as i32,
                            number: if track.index > 0 {
                                track.index as i32
                            } else {
                                track_index as i32 + 1
                            },
                            title: track.title.as_str().into(),
                            description: format!("{} · {}", album.parent_title, album.title).into(),
                            time: clock(track.duration / 1000).into(),
                            art: self
                                .artwork
                                .get(&album.rating_key)
                                .cloned()
                                .unwrap_or_default(),
                        });
                    }
                }
            }
        }
        self.songs.set_vec(songs);
        self.visible = visible;
        // Sort keys: artist ignoring a leading "The ", case-insensitive text.
        let text = |value: &str| {
            let lower = value.trim().to_lowercase();
            lower.strip_prefix("the ").map(str::to_owned).unwrap_or(lower)
        };
        let keys: HashMap<usize, (String, String, u32, u64)> = self
            .visible
            .iter()
            .map(|&index| {
                let album = &self.albums[index];
                (index, (text(&album.parent_title), text(&album.title), album.year, album.added_at))
            })
            .collect();
        let sort = self.album_sort;
        self.visible.sort_by(|a, b| {
            let (artist_a, title_a, year_a, added_a) = &keys[a];
            let (artist_b, title_b, year_b, added_b) = &keys[b];
            match sort {
                // Artist A–Z / Z–A, each artist's newest album first.
                2 | 3 => {
                    let artist = if sort == 2 { artist_a.cmp(artist_b) } else { artist_b.cmp(artist_a) };
                    artist.then(year_b.cmp(year_a)).then(title_a.cmp(title_b))
                }
                // Newest / oldest first, then artist and title A–Z.
                4 | 5 => {
                    let year = if sort == 4 { year_b.cmp(year_a) } else { year_a.cmp(year_b) };
                    year.then(artist_a.cmp(artist_b)).then(title_a.cmp(title_b))
                }
                // Recently added first.
                6 => added_b.cmp(added_a).then(artist_a.cmp(artist_b)).then(title_a.cmp(title_b)),
                // Title A–Z / Z–A, then artist.
                _ => {
                    let title = if sort == 1 { title_b.cmp(title_a) } else { title_a.cmp(title_b) };
                    title.then(artist_a.cmp(artist_b))
                }
            }
        });
        match self.album_group {
            1 => self
                .visible
                .sort_by_cached_key(|&index| self.albums[index].parent_title.to_lowercase()),
            2 => self
                .visible
                .sort_by_key(|&index| std::cmp::Reverse(self.albums[index].year)),
            _ => {}
        }
        self.rebuild_album_rows();
        self.album_model.set_vec(
            self.visible
                .iter()
                .map(|&index| {
                    let album = &self.albums[index];
                    Album {
                        key: album.rating_key.as_str().into(),
                        title: album.title.as_str().into(),
                        artist: album.parent_title.as_str().into(),
                        year: if album.year > 0 {
                            album.year.to_string().into()
                        } else {
                            "".into()
                        },
                        art: self
                            .artwork
                            .get(&album.rating_key)
                            .cloned()
                            .unwrap_or_default(),
                    }
                })
                .collect::<Vec<_>>(),
        );
    }

    fn publish_plex_libraries(&self, ui: &Sonic) {
        let Some(plex) = &self.plex else {
            ui.set_plex_libraries(ModelRc::default());
            return;
        };
        let chosen = plex.chosen_sections(&self.data.preferences.plex_libraries);
        ui.set_plex_libraries(ModelRc::new(VecModel::from(
            plex.sections
                .iter()
                .map(|(key, title)| PlexLibrary {
                    title: if title.is_empty() {
                        "Music".into()
                    } else {
                        title.as_str().into()
                    },
                    selected: chosen.contains(key),
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn apply_plex_connection(&mut self, ui: &Sonic, plex: Plex) {
        ui.set_connection_type(if plex.is_local() {
            "Local network".into()
        } else {
            "Other network".into()
        });
        ui.set_streaming_endpoint(plex.server().to_string().trim_end_matches('/').into());
        // A different server numbers its songs differently: drop what was kept
        // per song for the old one, so nothing plays or shows the wrong song.
        if cache::set_server(&plex.server_id) {
            plex::forget_loudness();
            clear_cover_cache();
            self.lyrics_cache.retain(|key, _| key.starts_with("local"));
        }
        self.plex = Some(plex);
        ui.set_connected(true);
    }

    fn invalidate_library_cache(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        self.cache_generation += 1;
        self.tracks_pending.clear();
        self.loaded_tracks
            .retain(|key, _| key.starts_with("local-album:"));
        self.pending_art.clear();
        self.missing_art.clear();
        self.artwork.clear();
        let query = self.query.clone();
        self.filter(&query);
        ui.set_selected_art(Image::default());
        self.publish_queue(ui);
        self.track_art_changed = true;
        self.fetch_tracks(ui.get_selected_key().as_str(), tx);
    }

    fn fetch_tracks(&mut self, key: &str, tx: &Sender<Event>) {
        if self.loaded_tracks.contains_key(key) || self.tracks_pending.contains(key) {
            return;
        }
        let Some(plex) = self.plex.clone() else {
            return;
        };
        let Some(&index) = self.lookup.get(key) else {
            return;
        };
        let album = self.albums[index].clone();
        self.tracks_pending.insert(key.to_owned());
        let generation = self.cache_generation;
        let tx = tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::Tracks(
                generation,
                album.rating_key.clone(),
                plex.tracks(&album),
            ));
        });
    }

    fn rebuild_album_rows(&self) {
        let mut rows = Vec::new();
        let mut offset = 0;
        while offset < self.visible.len() {
            let group_label = |index: usize| match self.album_group {
                1 => {
                    let artist = &self.albums[self.visible[index]].parent_title;
                    if artist.is_empty() {
                        "Unknown artist".into()
                    } else {
                        artist.clone()
                    }
                }
                2 => {
                    let year = self.albums[self.visible[index]].year;
                    if year == 0 {
                        "Unknown year".into()
                    } else {
                        year.to_string()
                    }
                }
                _ => String::new(),
            };
            let label = group_label(offset);
            let mut end = offset + 1;
            while end < self.visible.len() && group_label(end).eq_ignore_ascii_case(&label) {
                end += 1;
            }
            for start in (offset..end).step_by(self.album_columns) {
                let row_end = end.min(start + self.album_columns);
                rows.push(AlbumRow {
                    offset: start as i32,
                    count: (row_end - start) as i32,
                    has_year: self.visible[start..row_end]
                        .iter()
                        .any(|&index| self.albums[index].year > 0),
                    heading: if start == offset {
                        label.to_uppercase().into()
                    } else {
                        "".into()
                    },
                });
            }
            offset = end;
        }
        self.album_rows.set_vec(rows);
    }

    fn rebuild_library(&mut self, ui: &Sonic) {
        self.albums = self.plex_albums.clone();
        self.albums
            .extend(self.local_albums.iter().map(|(album, _)| album.clone()));
        self.lookup = self
            .albums
            .iter()
            .enumerate()
            .map(|(i, album)| (album.rating_key.clone(), i))
            .collect();
        let query = self.query.clone();
        self.filter(&query);
        ui.set_local_count(
            self.local_albums
                .iter()
                .map(|(_, tracks)| tracks.len() as i32)
                .sum(),
        );
    }

    /// The folders local files come from: the chosen ones, or Music\SonicMusic.
    fn local_roots(&self) -> Vec<PathBuf> {
        let chosen = &self.data.preferences.local_folders;
        if chosen.is_empty() {
            local::folder().into_iter().collect()
        } else {
            chosen.iter().map(PathBuf::from).collect()
        }
    }

    fn publish_local_folders(&self, ui: &Sonic) {
        let folders: Vec<slint::SharedString> = self
            .local_roots()
            .iter()
            .map(|path| path.display().to_string().into())
            .collect();
        ui.set_local_folders(ModelRc::new(VecModel::from(folders)));
    }

    /// Adds a folder to load local files from, then rescans.
    fn add_local_folder(&mut self, ui: &Sonic, tx: &Sender<Event>, path: PathBuf) {
        if !path.is_dir() {
            ui.set_local_status(format!("Not a folder: {}", path.display()).into());
            return;
        }
        let mut folders = self.local_roots();
        if !folders.contains(&path) {
            folders.push(path);
        }
        self.set_local_folders(ui, tx, folders);
    }

    fn set_local_folders(&mut self, ui: &Sonic, tx: &Sender<Event>, folders: Vec<PathBuf>) {
        let default = local::folder().ok();
        self.data.preferences.local_folders = if folders.len() == 1 && default.as_ref() == folders.first() {
            Vec::new()
        } else {
            folders.iter().map(|path| path.display().to_string()).collect()
        };
        self.save(ui, "Saved the local music folders.");
        self.publish_local_folders(ui);
        if ui.get_local_enabled() {
            self.scan_local(ui, tx);
        }
    }

    fn scan_local(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let roots = self.local_roots();
        self.local_scan += 1;
        let generation = self.local_scan;
        let tx = tx.clone();
        ui.set_local_status("Scanning music files…".into());
        thread::spawn(move || {
            let _ = tx.send(Event::LocalLibrary(generation, local::scan_folders(&roots)));
        });
    }

    fn close_album(&mut self, ui: &Sonic) {
        self.tracks.clear();
        ui.set_selected_key("".into());
        ui.set_album_title("".into());
        ui.set_album_year("".into());
        ui.set_album_artist("".into());
        ui.set_tracks(ModelRc::default());
    }

    fn present_tracks(&mut self, ui: &Sonic, tracks: Vec<Entry>) {
        ui.set_tracks(track_model(&tracks));
        self.tracks = tracks;
    }

    fn publish_eq(&self, ui: &Sonic) {
        self.equalizer.update(&self.eq_gains, self.eq_preamp);
        ui.set_eq_gains(ModelRc::new(VecModel::from(self.eq_gains.to_vec())));
        ui.set_eq_preamp(self.eq_preamp);
        self.update_eq_curve(ui);
    }

    fn update_eq_curve(&self, ui: &Sonic) {
        let (line, area) = eq::curve(&self.eq_gains);
        ui.set_eq_line(line.into());
        ui.set_eq_area(area.into());
    }

    fn publish_playlists(&self, ui: &Sonic) {
        let names = self
            .data
            .playlists
            .iter()
            .map(|list| list.name.as_str().into())
            .collect::<Vec<_>>();
        ui.set_playlists(ModelRc::new(VecModel::from(names)));
        let cards = self
            .data
            .playlists
            .iter()
            .map(|playlist| {
                let artwork = if playlist.cover.is_empty() {
                    self.playlist_mosaic(playlist)
                } else {
                    custom_cover(&playlist.cover)
                };
                PlaylistCard {
                    name: playlist.name.as_str().into(),
                    count: playlist.items.len() as i32,
                    has_art: artwork.is_some(),
                    artwork: artwork.unwrap_or_default(),
                }
            })
            .collect::<Vec<_>>();
        ui.set_playlist_cards(ModelRc::new(VecModel::from(cards)));

        let last = self.data.playlists.len() as i32 - 1;
        let target = if ui.get_playlist_target() < 0 && last >= 0 {
            0
        } else {
            ui.get_playlist_target().min(last)
        };
        ui.set_playlist_target(target);
        self.select_playlist(ui, ui.get_playlist_current().min(last));
    }

    /// Up to four tracks from different albums, in playlist order, for its cover mosaic.
    fn mosaic_sources(playlist: &Playlist) -> Vec<&Entry> {
        let mut seen = HashSet::new();
        playlist
            .items
            .iter()
            .filter(|track| seen.insert(track_art_key(track)))
            .take(4)
            .collect()
    }

    /// A 2x2 cover built from the playlist's albums once their art has loaded.
    fn playlist_mosaic(&self, playlist: &Playlist) -> Option<Image> {
        let keys: Vec<String> = Self::mosaic_sources(playlist)
            .into_iter()
            .map(track_art_key)
            .collect();
        if keys.is_empty() {
            return None;
        }
        if let Some(image) = self.mosaics.borrow().get(&keys) {
            return Some(image.clone());
        }
        let covers: Vec<&Image> = keys
            .iter()
            .filter_map(|key| self.artwork.get(key))
            .collect();
        if covers.len() < keys.len() {
            return None;
        }
        let image = mosaic(&covers)?;
        let mut mosaics = self.mosaics.borrow_mut();
        if mosaics.len() >= 24 {
            mosaics.clear();
        }
        mosaics.insert(keys, image.clone());
        Some(image)
    }

    fn select_playlist(&self, ui: &Sonic, row: i32) {
        ui.set_playlist_current(row);
        if let Some(list) = self.data.playlists.get(row as usize) {
            ui.set_playlist_name(list.name.as_str().into());
            let cover = if list.cover.is_empty() {
                self.playlist_mosaic(list)
            } else {
                custom_cover(&list.cover)
            };
            ui.set_playlist_has_art(cover.is_some());
            ui.set_playlist_cover(cover.unwrap_or_default());
            ui.set_playlist_items(ModelRc::new(VecModel::from(
                list.items
                    .iter()
                    .map(|entry| self.queue_track(entry))
                    .collect::<Vec<_>>(),
            )));
        } else {
            ui.set_playlist_name("".into());
            ui.set_playlist_cover(Image::default());
            ui.set_playlist_has_art(false);
            ui.set_playlist_items(ModelRc::default());
        }
    }

    fn save(&mut self, ui: &Sonic, message: &str) {
        self.capture_preferences(ui);
        if !self.can_save {
            ui.set_notice(
                "Your saved data couldn't be read, so changes only last until Sonic closes.".into(),
            );
        } else {
            match library::save(&self.data) {
                Ok(()) => ui.set_notice(message.into()),
                Err(error) => ui.set_playback_error(format!("Couldn't save: {error}").into()),
            }
        }
    }

    fn capture_preferences(&mut self, ui: &Sonic) {
        self.data.preferences = Preferences {
            window: self.window,
            theme: ui.get_theme_value().to_string(),
            text_mode: ui.get_text_mode(),
            auto_art_theme: ui.get_auto_art_theme(),
            sidebar: ui.get_sidebar_width(),
            track_panel: ui.get_track_panel_width(),
            lock_layout: ui.get_layout_locked(),
            list_view: ui.get_list_mode(),
            local_enabled: ui.get_local_enabled(),
            volume: self.volume,
            muted: self.muted,
            shuffled: self.shuffled,
            repeat_mode: self.repeat_mode,
            eq_gains: self.eq_gains,
            eq_preamp: self.eq_preamp,
            eq_preset: ui.get_eq_preset_index(),
            normalizer: ui.get_normalizer_enabled(),
            online_lyrics: ui.get_online_lyrics(),
            plex_libraries: self.data.preferences.plex_libraries.clone(),
            plex_address: ui.get_plex_address().trim().to_owned(),
            audio_device: self.data.preferences.audio_device.clone(),
            local_folders: self.data.preferences.local_folders.clone(),
            art_theme: self.art_theme,
            close_to_tray: ui.get_close_to_tray(),
            gpu_rendering: ui.get_gpu_rendering(),
            jam_name: ui.get_jam_name().trim().to_owned(),
            jam_avatar: self.data.preferences.jam_avatar.clone(),
            jam_server: ui.get_jam_server().trim().to_owned(),
            jam_client: self.data.preferences.jam_client.clone(),
            font: ui.get_font_index(),
            discord_id: ui.get_discord_id().trim().to_owned(),
            discord_image: ui.get_discord_image().trim().to_owned(),
            streaming_local: ui.get_streaming_local(),
            streaming_remote: ui.get_streaming_remote(),
        };
    }

    fn restore_playback(&mut self, ui: &Sonic) {
        if self.playback_restored || !self.queue.is_empty() {
            return;
        }
        let Some(saved) = &self.data.playback else {
            return;
        };
        if saved.queue.is_empty()
            || saved
                .server_id
                .as_ref()
                .is_some_and(|id| !self.plex.as_ref().is_some_and(|plex| plex.server_id == *id))
            || (saved.server_id.is_none()
                && saved.queue.iter().any(|track| track.local_path.is_none()))
        {
            return;
        }
        let saved_position = saved.position;
        self.playback_restored = true;
        self.current = saved.current.min(saved.queue.len() - 1);
        self.queue.clone_from(&saved.queue);
        self.queue_edited = saved.edited;
        self.original_order.clone_from(&saved.original_order);
        self.publish_queue(ui);
        self.present_queued_track(ui);
        if let Some(track) = self.queue.get(self.current)
            && saved_position > 1.0
            && saved_position < track.duration as f32 / 1000.0 - 1.0
        {
            self.resume = Some((track.rating_key.clone(), saved_position));
            ui.set_position(saved_position);
            ui.set_elapsed(clock(saved_position as u64).into());
        }
    }

    /// Follows the current track: fetches its lyrics once and keeps the sung line highlighted.
    fn sync_lyrics(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let track = self.queue.get(self.current);
        let key = track.map(|t| t.rating_key.clone()).unwrap_or_default();
        if key != self.lyrics_key {
            self.lyrics_key.clone_from(&key);
            if self.lyrics_failed.remove(&key) {
                self.lyrics_cache.remove(&key);
            }
            if self.lyrics_cache.contains_key(&key) || key.is_empty() {
                self.present_lyrics(ui);
            } else if let Some(track) = track.cloned() {
                self.lyrics.clear();
                ui.set_lyrics(ModelRc::default());
                ui.set_lyrics_status("Looking for lyrics…".into());
                ui.set_lyrics_loading(true);
                self.fetch_lyrics(ui, tx, track);
            }
        }
        // Preload the next track's lyrics so they're ready the moment it starts.
        if !self.lyrics_pending.is_empty() {
            return self.highlight_lyric(ui);
        }
        if let Some(next) = self.queue.get(self.current + 1).cloned()
            && !self.lyrics_cache.contains_key(&next.rating_key)
        {
            self.fetch_lyrics(ui, tx, next);
        }
        self.highlight_lyric(ui);
    }

    fn fetch_lyrics(&mut self, ui: &Sonic, tx: &Sender<Event>, track: Entry) {
        if !self.lyrics_pending.insert(track.rating_key.clone()) {
            return;
        }
        let (tx, online) = (tx.clone(), ui.get_online_lyrics());
        thread::spawn(move || {
            let _ = tx.send(Event::Lyrics(
                track.rating_key.clone(),
                lyrics::find(&track, online),
            ));
        });
    }

    fn highlight_lyric(&mut self, ui: &Sonic) {
        if ui.get_lyrics_synced() {
            let index = lyrics::current(&self.lyrics, ui.get_position());
            if index != self.lyric_index {
                self.lyric_index = index;
                ui.set_lyric_index(index);
            }
        }
    }

    fn present_lyrics(&mut self, ui: &Sonic) {
        let found = self.lyrics_cache.get(&self.lyrics_key).cloned().flatten();
        self.lyrics = found.unwrap_or_default();
        let synced = self.lyrics.first().is_some_and(|line| line.time.is_some());
        let slots = lyrics::layout(&self.lyrics, self.lyrics_chars);
        ui.set_lyrics(ModelRc::new(VecModel::from(
            self.lyrics
                .iter()
                .zip(slots)
                .map(|(line, (y, height))| LyricLine {
                    text: line.text.as_str().into(),
                    time: line.time.unwrap_or(-1.0),
                    y,
                    height,
                })
                .collect::<Vec<_>>(),
        )));
        ui.set_lyrics_synced(synced);
        ui.set_lyrics_loading(false);
        self.lyric_index = -1;
        ui.set_lyric_index(-1);
        ui.set_lyrics_status(if self.lyrics_key.is_empty() || !self.lyrics.is_empty() {
            "".into()
        } else if self.lyrics_failed.contains(&self.lyrics_key) {
            "Couldn't look up lyrics right now.".into()
        } else if ui.get_online_lyrics() {
            "No lyrics found for this song.".into()
        } else {
            "No lyrics found. Online lookup is off in Settings.".into()
        });
    }

    /// Keeps the current track (playing or paused) and removes everything else.
    fn clear_up_next(&mut self, ui: &Sonic) {
        let track = self.queue[self.current].clone();
        if !self.original_order.is_empty() {
            self.original_order = vec![track.rating_key.clone()];
        }
        self.queue = vec![track];
        self.current = 0;
        self.queue_edited = false;
        // publish_queue also cancels a preloaded hand-off to the removed next track.
        self.publish_queue(ui);
        ui.set_notice("Up next cleared".into());
    }

    fn present_queued_track(&mut self, ui: &Sonic) {
        if let Some(track) = self.queue.get(self.current) {
            ui.set_track_key(track.rating_key.as_str().into());
            ui.set_track_title(track.title.as_str().into());
            ui.set_track_artist(track.artist().into());
            ui.set_duration(track.duration as f32 / 1000.0);
            ui.set_total(clock(track.duration / 1000).into());
            if let Some(art) = self
                .artwork
                .get(&track_art_key(track))
                .or_else(|| self.artwork.get(&track.parent_rating_key))
            {
                ui.set_playing_art(art.clone());
                self.art_album.clone_from(&track.parent_rating_key);
            }
        }
    }

    fn flush_session(&mut self, ui: &Sonic, exact: bool) -> Result<()> {
        if !self.can_save {
            return Ok(());
        }
        let previous = self.data.preferences.clone();
        self.capture_preferences(ui);
        let playback = if self.queue.is_empty() {
            if self.playback_restored {
                None
            } else {
                self.data.playback.clone()
            }
        } else {
            'snapshot: {
            let server_id = if self.queue.iter().any(|track| track.local_path.is_none()) {
                // Offline: the server the queue was last saved for. With none
                // known, keep the last saved queue (but still save settings).
                match self
                    .plex
                    .as_ref()
                    .map(|plex| plex.server_id.clone())
                    .or_else(|| self.data.playback.as_ref().and_then(|saved| saved.server_id.clone()))
                {
                    Some(id) => Some(id),
                    None => break 'snapshot self.data.playback.clone(),
                }
            } else {
                None
            };
            // Not started since reopening: keep the saved position.
            let started = self
                .player
                .as_ref()
                .is_some_and(|player| !player.sink.empty());
            let position = match &self.resume {
                Some((_, position)) if !started => *position,
                _ if exact => ui.get_position(),
                // Rounded while running so the file isn't rewritten every couple of seconds.
                _ => (ui.get_position() / 5.0).floor() * 5.0,
            };
            Some(PlaybackSnapshot {
                queue: self.queue.clone(),
                current: self.current,
                server_id,
                original_order: self.original_order.clone(),
                position,
                edited: self.queue_edited,
            })
            }
        };
        if self.data.playback != playback || previous != self.data.preferences {
            let old = std::mem::replace(&mut self.data.playback, playback);
            // The regular saves while playing go to disk in the background; the
            // last one, on exit, waits until it's written.
            let saved = if exact {
                library::save(&self.data)
            } else {
                library::save_in_background(&self.data)
            };
            if let Err(error) = saved {
                self.data.playback = old;
                self.data.preferences = previous;
                return Err(error);
            }
        }
        Ok(())
    }

    fn add_to_playlist(&mut self, ui: &Sonic, list: usize, track: i32) {
        let tracks = if track < 0 {
            &self.tracks[..]
        } else {
            let Some(track) = self.tracks.get(track as usize) else {
                return;
            };
            std::slice::from_ref(track)
        };
        self.save_tracks_to_playlist(ui, list, &tracks.to_vec());
    }

    fn save_tracks_to_playlist(&mut self, ui: &Sonic, list: usize, tracks: &[Entry]) {
        let Some(playlist) = self.data.playlists.get_mut(list) else {
            ui.set_notice("Select a playlist first.".into());
            return;
        };
        if tracks.is_empty() {
            return;
        }
        if tracks.iter().any(|track| track.local_path.is_none()) {
            let Some(plex) = &self.plex else {
                ui.set_notice("Connect to Plex to add this to a playlist.".into());
                return;
            };
            if playlist
                .server_id
                .as_ref()
                .is_some_and(|id| *id != plex.server_id)
            {
                ui.set_notice("That playlist belongs to a different Plex server.".into());
                return;
            }
            playlist.server_id = Some(plex.server_id.clone());
        }
        let mut present: HashSet<_> = playlist
            .items
            .iter()
            .map(|t| t.rating_key.clone())
            .collect();
        let added = tracks
            .iter()
            .filter(|t| present.insert(t.rating_key.clone()))
            .cloned()
            .collect::<Vec<_>>();
        if added.is_empty() {
            ui.set_notice("Already in this playlist.".into());
            return;
        }
        playlist.items.extend(added);
        let message = format!("Added to {}", playlist.name);
        self.publish_playlists(ui);
        self.save(ui, &message);
    }

    fn refresh_theme(&self, ui: &Sonic) {
        let seed = parse_theme(ui.get_theme_value().as_str()).unwrap_or([15, 23, 42]);
        let bg = if ui.get_auto_art_theme() {
            self.art_theme.unwrap_or(seed)
        } else {
            seed
        };
        let theme = theme_colors(bg, ui.get_text_mode());
        ui.set_theme_swatch(color(seed));
        let target = [
            bg,
            theme.surface,
            theme.border,
            theme.hover,
            theme.selected,
            theme.text,
            theme.muted,
            theme.accent,
            theme.accent_text,
            theme.accent_ink,
        ];
        let fade = &self.theme_fade;
        let Some(from) = fade.displayed.get() else {
            apply_palette(ui, target);
            fade.displayed.set(Some(target));
            return;
        };
        if from == target {
            return;
        }
        // Blend from whatever is on screen (even mid-fade) to the new colors.
        let (weak, displayed, timer) = (
            ui.as_weak(),
            fade.displayed.clone(),
            Rc::downgrade(&fade.timer),
        );
        let start = Instant::now();
        fade.timer
            .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let t = (start.elapsed().as_secs_f32() / 0.45).min(1.0);
                let eased = 1.0 - (1.0 - t).powi(3);
                let mix: PaletteColors = std::array::from_fn(|row| {
                    std::array::from_fn(|channel| {
                        let (a, b) = (
                            f32::from(from[row][channel]),
                            f32::from(target[row][channel]),
                        );
                        (a + (b - a) * eased).round() as u8
                    })
                });
                if let Some(ui) = weak.upgrade() {
                    apply_palette(&ui, mix);
                }
                displayed.set(Some(mix));
                if t >= 1.0
                    && let Some(timer) = timer.upgrade()
                {
                    timer.stop();
                }
            });
    }

    fn use_tracks(
        &mut self,
        ui: &Sonic,
        tx: &Sender<Event>,
        mut tracks: Vec<Entry>,
        action: i32,
        target: i32,
    ) {
        if tracks.is_empty() {
            return;
        }
        match action {
            0 => self.load_queue(ui, tx, tracks, 0),
            1 => {
                let was_empty = self.queue.is_empty();
                if !self.original_order.is_empty() {
                    self.original_order
                        .extend(tracks.iter().map(|track| track.rating_key.clone()));
                }
                self.queue.extend(tracks);
                self.queue_edited = true;
                if was_empty {
                    // Like the original, the first queued track is loaded (paused) in the player.
                    self.current = 0;
                    self.present_queued_track(ui);
                }
                self.publish_queue(ui);
                ui.set_notice("Added to queue".into());
            }
            2 => {
                fastrand::shuffle(&mut tracks);
                self.play_from(ui, tx, tracks, 0);
            }
            3 if target >= 0 => self.save_tracks_to_playlist(ui, target as usize, &tracks),
            _ => {}
        }
    }

    fn refresh_track_art(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        if self.track_art_changed && ui.get_dragged_track() < 0 && ui.get_playlist_drag() < 0 {
            self.track_art_changed = false;
            if ui.get_page() == 3 && ui.get_playlist_current() >= 0 {
                self.select_playlist(ui, ui.get_playlist_current());
            } else if ui.get_page() == 3 {
                // New album art may complete a playlist's cover mosaic.
                self.publish_playlists(ui);
            }
            if !self.queue.is_empty() {
                self.publish_queue(ui);
            }
        }
        // The sidebar mini queue is visible on every page while no album is open.
        let sidebar_queue = ui.get_selected_key().is_empty() && !self.queue.is_empty();
        if self.pending_art.len() >= 6 || !(matches!(ui.get_page(), 2 | 3) || sidebar_queue) {
            return;
        }
        let reachable = |playlist: &Playlist| {
            !playlist
                .server_id
                .as_ref()
                .is_some_and(|id| !self.plex.as_ref().is_some_and(|p| p.server_id == *id))
        };
        let tracks: Vec<Entry> = if ui.get_page() == 3 && ui.get_playlist_current() < 0 {
            // Playlists grid: art for each playlist's cover mosaic, then the mini queue.
            self.data
                .playlists
                .iter()
                .filter(|playlist| playlist.cover.is_empty() && reachable(playlist))
                .flat_map(Self::mosaic_sources)
                .chain(self.queue.get(self.current..).unwrap_or_default())
                .take(50)
                .cloned()
                .collect()
        } else if ui.get_page() != 3 {
            self.queue
                .get(self.current..)
                .unwrap_or_default()
                .iter()
                .take(50)
                .cloned()
                .collect()
        } else if let Some(playlist) = self.data.playlists.get(ui.get_playlist_current() as usize) {
            if !reachable(playlist) {
                return;
            }
            playlist.items.iter().take(50).cloned().collect()
        } else {
            return;
        };
        for track in &tracks {
            if self.pending_art.len() >= 4 {
                break;
            }
            let key = track_art_key(track);
            if self.artwork.contains_key(&key)
                || self.pending_art.contains(&key)
                || self.missing_art.contains(&key)
            {
                continue;
            }
            let thumb = if track.parent_thumb.is_empty() {
                &track.thumb
            } else {
                &track.parent_thumb
            };
            if thumb.is_empty() {
                continue;
            }
            let (path, plex, thumb, tx) = (
                track.local_path.clone(),
                self.plex.clone(),
                thumb.clone(),
                tx.clone(),
            );
            let saved = cover_file(&key).is_some_and(|f| f.is_file());
            if path.is_none() && plex.is_none() && !saved {
                continue;
            }
            self.pending_art.insert(key.clone());
            let generation = self.cache_generation;
            thread::spawn(move || {
                let art = match path {
                    Some(path) => local::art(&path).and_then(|bytes| decode_cover(&bytes)),
                    None => cached_or_plex_cover(plex.as_ref(), &key, &thumb),
                };
                let _ = tx.send(Event::Artwork(generation, key, art));
            });
        }
    }

    fn queue_track(&self, track: &Entry) -> QueueTrack {
        let key = track_art_key(track);
        let art = self
            .artwork
            .get(&key)
            .or_else(|| self.artwork.get(&track.parent_rating_key));
        QueueTrack {
            title: track.title.as_str().into(),
            artist: track.artist().into(),
            album: track.parent_title.as_str().into(),
            album_key: key.into(),
            time: clock(track.duration / 1000).into(),
            number: track.index as i32,
            art: art.cloned().unwrap_or_default(),
        }
    }

    fn publish_queue(&self, ui: &Sonic) {
        if let Some(handoff) = &self.handoff
            && !self
                .next_index(true)
                .is_some_and(|index| self.queue[index] == handoff.track)
        {
            handoff.cancel.store(true, Ordering::Relaxed);
        }
        let tracks = self
            .queue
            .iter()
            .map(|track| self.queue_track(track))
            .collect::<Vec<_>>();
        ui.set_queue_lines(ModelRc::new(VecModel::from(queue_lines(
            &tracks,
            self.current,
        ))));
        ui.set_sidebar_lines(ModelRc::new(VecModel::from(sidebar_lines(
            &tracks,
            self.current,
        ))));
        ui.set_queue(ModelRc::new(VecModel::from(tracks)));
        let total = self
            .queue
            .iter()
            .skip(self.current)
            .map(|track| track.duration)
            .sum::<u64>()
            / 1000;
        // Same wording as the original header: "1H 6M" or "42M".
        let label = if total >= 3600 {
            format!("{}H {}M", total / 3600, (total / 60) % 60)
        } else {
            format!("{}M", total / 60)
        };
        ui.set_queue_duration(label.into());
        ui.set_current_track(if self.queue.is_empty() {
            -1
        } else {
            self.current as i32
        });
    }

    fn queue_album(&mut self, ui: &Sonic, tx: &Sender<Event>, index: usize) {
        self.play_from(ui, tx, self.tracks.clone(), index);
    }

    /// Plays `tracks` (an album, search result or shuffle) from `selected`. If the
    /// queue is just the last album played, it's replaced; if it was built by hand,
    /// the new songs take the current song's place and the rest stays queued.
    fn play_from(&mut self, ui: &Sonic, tx: &Sender<Event>, tracks: Vec<Entry>, selected: usize) {
        if self.queue_edited {
            self.splice_play(ui, tx, tracks, selected);
        } else {
            self.load_queue(ui, tx, tracks, selected);
        }
    }

    fn splice_play(&mut self, ui: &Sonic, tx: &Sender<Event>, tracks: Vec<Entry>, selected: usize) {
        let Some(track) = tracks.get(selected) else {
            return;
        };
        if track.local_path.is_none() && self.plex.is_none() {
            ui.set_playback_error("Connect to Plex to play this song.".into());
            return;
        }
        self.scrobble(tx);
        let index = place_tracks(&mut self.queue, self.current, true, tracks, selected);
        self.original_order.clear();
        self.start(ui, tx, index);
        self.publish_queue(ui);
    }

    fn load_queue(&mut self, ui: &Sonic, tx: &Sender<Event>, mut tracks: Vec<Entry>, mut index: usize) {
        let Some(selected) = tracks.get(index) else {
            return;
        };
        if selected.local_path.is_none() && self.plex.is_none() {
            ui.set_playback_error("Connect to Plex to play this song.".into());
            return;
        }
        self.scrobble(tx);
        self.original_order.clear();
        // Shuffle is on: the chosen song plays first, then the rest in a random
        // order (turning shuffle off puts them back in order).
        if self.shuffled {
            self.original_order = tracks.iter().map(|track| track.rating_key.clone()).collect();
            let chosen = tracks.remove(index);
            fastrand::shuffle(&mut tracks);
            tracks.insert(0, chosen);
            index = 0;
        }
        let index = place_tracks(&mut self.queue, self.current, false, tracks, index);
        self.queue_edited = false;
        self.start(ui, tx, index);
        self.publish_queue(ui);
    }

    fn scrobble(&mut self, tx: &Sender<Event>) {
        let started = self.started_at.take();
        let listened = std::mem::take(&mut self.listened);
        self.was_playing = false;
        let (Some(started), Some(session), Some(track)) = (
            started,
            self.fm_session.clone(),
            self.queue.get(self.current).cloned(),
        ) else {
            return;
        };
        if track.duration <= 30_000
            || listened < Duration::from_millis((track.duration / 2).min(240_000))
        {
            return;
        }
        let (tx, generation) = (tx.clone(), self.fm_generation);
        thread::spawn(move || {
            if let Err(error) = session.scrobble(&track, started) {
                let _ = tx.send(Event::FmError(generation, error.to_string()));
            }
        });
    }

    fn next_index(&self, finished: bool) -> Option<usize> {
        if self.queue.is_empty() {
            None
        } else if finished && self.repeat_mode == 2 {
            Some(self.current)
        } else if self.current + 1 < self.queue.len() {
            Some(self.current + 1)
        } else if self.repeat_mode == 1 {
            Some(0)
        } else {
            None
        }
    }

    fn advance(&mut self, ui: &Sonic, tx: &Sender<Event>, finished: bool) {
        if let Some(index) = self.next_index(finished) {
            if !finished
                && self.next_index(true) == Some(index)
                && let Some(handoff) = &mut self.handoff
                && handoff.track == self.queue[index]
                && let Some(player) = &self.player
                && !player.sink.is_paused()
            {
                if !handoff.skip_requested && !handoff.started.load(Ordering::Acquire) {
                    handoff.skip_requested = true;
                    player.sink.skip_one();
                }
                return;
            }
            self.start(ui, tx, index);
        } else if finished {
            self.queue_ended = true;
            ui.set_notice("End of queue".into());
        }
    }

    /// A song failed to open: where it was meant to start (and whether paused)
    /// no longer applies to whatever plays next.
    fn forget_resume(&mut self) {
        self.resume = None;
        self.resume_clock = None;
        self.pause_after_start = false;
    }

    /// Stops the sound but keeps the queue (the end of the queue was removed).
    fn stop_playback(&mut self, ui: &Sonic) {
        self.cancel_handoff();
        self.discard_prefetch();
        self.cancel_audio.store(true, Ordering::Relaxed);
        self.generation += 1;
        self.loading = false;
        self.seeking = false;
        self.pending_seek = None;
        ui.set_track_loading(false);
        if let Some(player) = &mut self.player {
            player.sink.stop();
            player.sink = Arc::new(Sink::connect_new(player._stream.mixer()));
            player.download = None;
        }
        ui.set_playing(false);
    }

    fn cancel_handoff(&mut self) {
        if let Some(handoff) = self.handoff.take() {
            handoff.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn sync_handoff(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let Some(handoff) = &self.handoff else { return };
        let index = self
            .next_index(true)
            .filter(|&index| self.queue[index] == handoff.track);
        if handoff.started.load(Ordering::Acquire) {
            if let Some(index) = index {
                let handoff = self.handoff.take();
                self.start_track(ui, tx, index, handoff);
            } else if let Some(index) = self.next_index(true) {
                self.start(ui, tx, index);
            } else {
                self.cancel_handoff();
                if let Some(player) = &self.player {
                    player.sink.stop();
                }
                ui.set_playing(false);
            }
        } else if index.is_none() || handoff.cancel.load(Ordering::Relaxed) {
            self.cancel_handoff();
        }
    }

    fn stop_and_clear(&mut self, ui: &Sonic) {
        self.cancel_handoff();
        self.discard_prefetch();
        self.cancel_audio.store(true, Ordering::Relaxed);
        self.generation += 1;
        self.seeking = false;
        self.pending_seek = None;
        self.loading = false;
        ui.set_track_loading(false);
        ui.set_playback_error("".into());
        self.queue.clear();
        self.queue_edited = false;
        self.playback_restored = true;
        self.original_order.clear();
        self.history.clear();
        self.history_cursor = None;
        self.current = 0;
        if let Some(player) = &mut self.player {
            player.sink.stop();
            player.sink = Arc::new(Sink::connect_new(player._stream.mixer()));
            player.download = None;
        }
        ui.set_playing(false);
        ui.set_track_key("".into());
        ui.set_track_title("—".into());
        ui.set_track_artist("No track".into());
        ui.set_playing_art(Image::default());
        self.art_album.clear();
        self.art_theme = None;
        self.refresh_theme(ui);
        ui.set_duration(0.0);
        ui.set_position(0.0);
        ui.set_total("0:00".into());
        ui.set_elapsed("0:00".into());
        ui.set_notice("Queue cleared".into());
        self.publish_queue(ui);
    }

    fn apply_volume(&self, ui: &Sonic) {
        let volume = if self.muted { 0.0 } else { self.volume };
        if let Some(player) = &self.player {
            player.sink.set_volume(volume);
        }
        ui.set_volume_level(volume * 100.0);
    }

    fn record_history(&mut self, track: &Entry) {
        if self
            .history_cursor
            .and_then(|index| self.history.get(index))
            .is_some_and(|entry| entry.rating_key == track.rating_key)
        {
            return;
        }
        if self
            .history
            .last()
            .is_none_or(|entry| entry.rating_key != track.rating_key)
        {
            self.history.push(track.clone());
        }
        self.history_cursor = self.history.len().checked_sub(1);
    }

    fn previous_from_history(&mut self, ui: &Sonic, tx: &Sender<Event>) -> bool {
        let Some(index) = self.history_cursor.and_then(|cursor| cursor.checked_sub(1)) else {
            return false;
        };
        let Some(track) = self.history.get(index).cloned() else {
            return false;
        };
        self.scrobble(tx);
        self.history_cursor = Some(index);
        self.original_order.insert(0, track.rating_key.clone());
        self.queue.insert(0, track);
        self.current += 1;
        self.start(ui, tx, 0);
        self.publish_queue(ui);
        true
    }

    fn discard_prefetch(&mut self) {
        if let Some(prefetch) = self.prefetch.take() {
            prefetch.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn preload_next(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        if !ui.get_playing() {
            return;
        }
        let Some(track) = self
            .next_index(true)
            .and_then(|index| self.queue.get(index))
            .cloned()
        else {
            self.discard_prefetch();
            return;
        };
        if self.handoff.is_some() {
            return;
        }
        let ready = self
            .prefetch
            .as_ref()
            .is_some_and(|prefetch| prefetch.key == track.rating_key && prefetch.audio.is_some());
        if ready
            && let Some(player) = &self.player
            && !player.sink.empty()
        {
            let mut prefetch = self.prefetch.take().unwrap();
            let audio = prefetch.audio.take().unwrap();
            let next = self.next_index(true).unwrap_or(self.current);
            let album = plex::album_neighbors(&self.queue, next);
            let level = audio.loudness.map_or(1.0, |l| l.gain(album));
            self.leveling_note = plex::leveling_note(audio.loudness, album);
            let started = Arc::new(AtomicBool::new(false));
            self.handoff = Some(Handoff {
                track,
                started: started.clone(),
                cancel: prefetch.cancel.clone(),
                download: audio.download,
                duration: audio.decoder.total_duration(),
                skip_requested: false,
            });
            player.sink.append(stream::NextSource {
                source: eq::Equalizer::new(audio.decoder, self.equalizer.clone()).with_level(level),
                started,
                cancelled: prefetch.cancel,
                previous: player.download.clone(),
            });
        } else {
            self.prefetch_track(tx, track);
        }
    }

    fn prefetch_track(&mut self, tx: &Sender<Event>, track: Entry) {
        if self
            .prefetch
            .as_ref()
            .is_some_and(|prefetch| prefetch.key == track.rating_key)
        {
            return;
        }
        if self
            .prefetch_failed
            .as_ref()
            .is_some_and(|(key, at)| *key == track.rating_key && at.elapsed() < PRELOAD_RETRY)
        {
            return;
        }
        self.discard_prefetch();
        self.prefetch_id += 1;
        let id = self.prefetch_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.prefetch = Some(Prefetch {
            id,
            key: track.rating_key.clone(),
            cancel: cancel.clone(),
            audio: None,
            playback_generation: None,
        });
        let (tx, plex) = (tx.clone(), self.plex.clone());
        thread::spawn(move || {
            let audio = load_audio(plex, track, cancel.clone());
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Event::Prefetched(id, audio));
            }
        });
    }

    fn start(&mut self, ui: &Sonic, tx: &Sender<Event>, index: usize) {
        self.cancel_handoff();
        // Trying the song (again) is a fresh start, in a jam too.
        self.jam_failed = None;
        self.start_track(ui, tx, index, None);
    }

    fn start_track(
        &mut self,
        ui: &Sonic,
        tx: &Sender<Event>,
        index: usize,
        handoff: Option<Handoff>,
    ) {
        let Some(track) = self.queue.get(index).cloned() else {
            return;
        };
        let plex = self.plex.clone();
        if track.local_path.is_none() && plex.is_none() {
            ui.set_playback_error("Connect to Plex to play this song.".into());
            return;
        }
        // Moving on within the same album keeps its cover (no blank-and-reload).
        // Another song from the album whose cover is showing keeps it: skipping or
        // playing on within an album doesn't blank and reload it.
        let same_album = !self.art_album.is_empty()
            && self.art_album == track.parent_rating_key
            && ui.get_playing_art().size().width > 0;
        self.scrobble(tx);
        self.cancel_audio.store(true, Ordering::Relaxed);
        self.cancel_audio = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        self.seeking = false;
        self.pending_seek = None;
        self.current = index;
        self.queue_ended = false;
        self.last_moved = Instant::now();
        self.stall_restarts = 0;
        // The next song is preloaded for gapless playback (and saved to the disk
        // cache); also have the one after it on disk, so skipping ahead is instant.
        if let Some(after) = self.queue.get(index + 2) {
            warm(&plex, after);
        }
        self.record_history(&track);
        self.playback_restored = true;
        self.loading = handoff.is_none();
        ui.set_track_loading(self.loading);
        ui.set_playback_error("".into());
        ui.set_current_track(index as i32);
        if handoff.is_none() {
            if let Some(player) = &mut self.player {
                player.sink.stop();
                player.sink = Arc::new(Sink::connect_new(player._stream.mixer()));
                player.download = None;
            }
            ui.set_playing(false);
        }
        ui.set_track_key(track.rating_key.as_str().into());
        ui.set_track_title(track.title.as_str().into());
        ui.set_track_artist(track.artist().into());
        ui.set_position(0.0);
        ui.set_duration(0.0);
        ui.set_elapsed("0:00".into());
        ui.set_total(clock(track.duration / 1000).into());
        if handoff.is_none() {
            // (The player shows its own loading state.)
        }
        let cancel = self.cancel_audio.clone();
        let generation = self.generation;
        if !same_album {
            // Show the album's cover from the library straight away (it's usually
            // loaded already); the sharper Now Playing copy replaces it when ready.
            ui.set_playing_art(self.artwork.get(&track.parent_rating_key).cloned().unwrap_or_default());
            self.art_album.clone_from(&track.parent_rating_key);
        }
        let thumb = if track.parent_thumb.is_empty() {
            &track.thumb
        } else {
            &track.parent_thumb
        };
        if same_album {
            // The cover is already showing.
        } else if track.local_path.is_some() && !track.thumb.is_empty() {
            let (art_tx, path) = (tx.clone(), track.local_path.clone());
            thread::spawn(move || {
                let art = path
                    .and_then(|p| local::art(&p))
                    .and_then(|data| decode_cover_at_size(&data, 640));
                let _ = art_tx.send(Event::PlayingArt(generation, art));
            });
        } else if !thumb.is_empty()
            && (plex.is_some() || cover_file(&track.parent_rating_key).is_some_and(|f| f.is_file()))
        {
            let (art_plex, art_tx, thumb, art_key) = (
                plex.clone(),
                tx.clone(),
                thumb.clone(),
                track.parent_rating_key.clone(),
            );
            thread::spawn(move || {
                let _ = art_tx.send(Event::PlayingArt(
                    generation,
                    cached_or_plex_cover_at_size(art_plex.as_ref(), &art_key, &thumb, NOW_ART_SIZE),
                ));
            });
        }
        if let Some(handoff) = handoff {
            self.cancel_audio = handoff.cancel;
            if let Some(player) = &mut self.player {
                player.download = handoff.download;
            }
            self.audio_started(ui, tx, handoff.duration);
            if self
                .player
                .as_ref()
                .is_some_and(|player| player.sink.is_paused())
            {
                ui.set_playing(false);
            }
            return;
        }
        if let Some(prefetch) = self.prefetch.as_mut().filter(|prefetch| {
            prefetch.key == track.rating_key && prefetch.playback_generation.is_none()
        }) {
            if let Some(audio) = prefetch.audio.take() {
                self.cancel_audio = prefetch.cancel.clone();
                self.prefetch = None;
                let _ = tx.send(Event::Audio(generation, Ok(audio)));
            } else {
                prefetch.playback_generation = Some(generation);
                self.cancel_audio = prefetch.cancel.clone();
            }
            return;
        }
        self.discard_prefetch();
        let tx = tx.clone();
        thread::spawn(move || {
            let audio = load_audio(plex, track, cancel.clone());
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Event::Audio(generation, audio));
            }
        });
    }

    fn receive(&mut self, ui: &Sonic, tx: &Sender<Event>, event: Event) {
        match event {
            Event::FmPending(generation, result) if generation == self.fm_generation => {
                self.fm_busy = false;
                match result {
                    Ok(pending) => {
                        self.fm_pending = Some(pending);
                        ui.set_lastfm_pending(true);
                        ui.set_lastfm_status(
                            "Approve Sonic on Last.fm, then finish sign-in.".into(),
                        );
                    }
                    Err(error) => ui.set_lastfm_status(error.to_string().into()),
                }
            }
            Event::FmConnected(generation, result) if generation == self.fm_generation => {
                self.fm_busy = false;
                match result {
                    Ok(session) => {
                        let status = if generation != 0 && session.save().is_err() {
                            format!(
                                "Connected as {} for this session. Sign-in could not be saved.",
                                session.username
                            )
                        } else {
                            format!("Connected as {}", session.username)
                        };
                        ui.set_lastfm_status(status.into());
                        ui.set_lastfm_connected(true);
                        ui.set_lastfm_pending(false);
                        self.fm_pending = None;
                        self.fm_session = Some(session);
                    }
                    Err(error) => ui.set_lastfm_status(error.to_string().into()),
                }
            }
            Event::FmTest(generation, result) if generation == self.fm_generation => match result {
                Ok(()) => {
                    if let Some(session) = &self.fm_session {
                        ui.set_lastfm_status(
                            format!("Connected as {} · Verified", session.username).into(),
                        );
                    }
                }
                Err(error) => ui.set_lastfm_status(format!("Test failed: {error}").into()),
            },
            Event::FmError(generation, message) if generation == self.fm_generation => {
                ui.set_lastfm_status(message.into());
            }
            Event::NoSavedPlex => {
                ui.set_connecting(false);
            }
            Event::PlexConnection(result) => {
                ui.set_connecting(false);
                ui.set_refreshing_connection(false);
                match result {
                    Ok(plex) => {
                        self.apply_plex_connection(ui, plex);
                        if !self.loading {
                            self.discard_prefetch();
                        }
                        // Only the address changed, not the library: keep the
                        // loaded tracks (search needs them) and covers, and give
                        // covers that failed over the old address another try.
                        self.cache_generation += 1;
                        self.tracks_pending.clear();
                        self.pending_art.clear();
                        self.missing_art.clear();
                        self.track_art_changed = true;
                        self.fetch_tracks(ui.get_selected_key().as_str(), tx);
                        // The network may have changed: reconnect the jam too.
                        if let Some(jam) = &self.jam {
                            jam.refresh();
                        }
                        ui.set_connection_status("Connection refreshed.".into());
                    }
                    Err(error) => ui.set_connection_status(
                        format!("Couldn't refresh the connection: {error}").into(),
                    ),
                }
            }
            Event::Library(result) => {
                ui.set_connecting(false);
                match result {
                    Ok((plex, albums)) => {
                        // Covers that failed while offline get another try.
                        self.missing_art.clear();
                        self.sync_library(plex.clone(), &albums, tx);
                        self.start_jam(&plex, tx);
                        let changed = self.plex_albums != albums;
                        self.apply_plex_connection(ui, plex);
                        self.publish_plex_libraries(ui);
                        self.plex_albums = albums;
                        if changed {
                            self.save_albums();
                        }
                        self.rebuild_library(ui);
                        self.restore_playback(ui);
                        // The song you were on is ready on disk before you press play.
                        if let Some(track) = self.queue.get(self.current) {
                            warm(&self.plex, track);
                        }
                        ui.set_status(format!("{} albums", self.albums.len()).into());
                    }
                    Err(err) => {
                        ui.set_connection_status(format!("{err}").into());
                        ui.set_status(format!("Plex: {err}").into());
                    }
                }
            }
            Event::LocalLibrary(generation, result)
                if generation == self.local_scan && ui.get_local_enabled() =>
            {
                match result {
                    Ok(albums) => {
                        self.loaded_tracks
                            .retain(|key, _| !key.starts_with("local-album:"));
                        self.loaded_tracks.extend(
                            albums
                                .iter()
                                .map(|(album, tracks)| (album.rating_key.clone(), tracks.clone())),
                        );
                        self.local_albums = albums;
                        self.rebuild_library(ui);
                        // Keep the open album in step with what's on disk now.
                        let open = ui.get_selected_key().to_string();
                        if open.starts_with("local-album:") {
                            match self.loaded_tracks.get(&open).cloned() {
                                Some(tracks) => self.present_tracks(ui, tracks),
                                None => self.close_album(ui),
                            }
                        }
                        ui.set_local_status(
                            format!("{} tracks loaded.", ui.get_local_count()).into(),
                        );
                    }
                    Err(error) => ui.set_local_status(format!("Local files: {error}").into()),
                }
            }
            Event::AlbumAction(generation, key, action, target, result)
                if generation == self.cache_generation =>
            {
                match result {
                    Ok(tracks) => {
                        self.loaded_tracks.insert(key, tracks.clone());
                        self.use_tracks(ui, tx, tracks, action, target);
                    }
                    Err(error) => ui.set_notice(format!("Couldn't load this album's songs: {error}").into()),
                }
            }
            Event::Tracks(generation, key, result) if generation == self.cache_generation => {
                if !self.tracks_pending.remove(&key) {
                    return;
                }
                let selected = ui.get_selected_key().as_str() == key;
                match result {
                    Ok(tracks) => {
                        self.loaded_tracks.insert(key, tracks.clone());
                        self.save_tracks();
                        if !self.query.is_empty() {
                            let query = self.query.clone();
                            self.filter(&query);
                        }
                        if selected {
                            self.present_tracks(ui, tracks);
                        }
                    }
                    Err(error) if selected => {
                        ui.set_tracks_status("Couldn't load these songs.".into());
                        ui.set_notice(format!("Couldn't load this album's songs: {error}").into());
                    }
                    Err(_) => {}
                }
            }
            Event::Artwork(generation, key, pixels) if generation == self.cache_generation => {
                if !self.pending_art.remove(&key) {
                    return;
                }
                if let Some(pixels) = pixels {
                    let art = Image::from_rgba8(pixels);
                    if ui.get_selected_key().as_str() == key {
                        ui.set_selected_art(art.clone());
                    }
                    let evicted = if self.artwork.len() >= 120 {
                        let evicted = self
                            .artwork
                            .keys()
                            .find(|cached| !self.on_screen.contains(*cached))
                            .cloned();
                        if let Some(key) = &evicted {
                            self.artwork.remove(key);
                        }
                        evicted
                    } else {
                        None
                    };
                    self.artwork.insert(key.clone(), art.clone());
                    if self
                        .queue
                        .get(self.current)
                        .is_some_and(|track| track_art_key(track) == key)
                        && ui.get_playing_art().size().width == 0
                    {
                        ui.set_playing_art(art.clone());
                    }
                    if matches!(ui.get_page(), 2 | 3) || ui.get_selected_key().is_empty() {
                        self.track_art_changed = true;
                    }
                    if let Some(evicted) = evicted
                        && let Some(index) = self.album_row(&evicted)
                        && let Some(mut row) = self.album_model.row_data(index)
                    {
                        row.art = Image::default();
                        self.album_model.set_row_data(index, row);
                    }
                    if let Some(index) = self.album_row(&key)
                        && let Some(mut row) = self.album_model.row_data(index)
                    {
                        row.art = art;
                        self.album_model.set_row_data(index, row);
                    }
                } else {
                    self.missing_art.insert(key);
                }
            }
            Event::SelectedArt(generation, key, pixels) if generation == self.cache_generation => {
                if ui.get_selected_key().as_str() == key
                    && let Some(pixels) = pixels
                {
                    ui.set_selected_art(Image::from_rgba8(pixels));
                }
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
                                    if item.artist.is_empty() {
                                        "Album".into()
                                    } else {
                                        item.artist.clone()
                                    }
                                } else {
                                    [item.artist.as_str(), item.album.as_str()]
                                        .into_iter()
                                        .filter(|s| !s.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · ")
                                };
                                let meta = if item.kind == "album" {
                                    format!(
                                        "{} tracks · {}",
                                        item.track_count,
                                        hub::format_size(item.size)
                                    )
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
                                format!("{count} result{}", if count == 1 { "" } else { "s" }).into()
                            },
                        );
                        for (i, item) in self.slsk_items.iter().enumerate() {
                            if !item.cover.is_empty() {
                                let (url, tx) = (item.cover.clone(), tx.clone());
                                thread::spawn(move || {
                                    let art = hub::fetch_image_bytes(&url)
                                        .and_then(|bytes| decode_cover_at_size(&bytes, 160));
                                    let _ = tx.send(Event::SlskCover(generation, i, art));
                                });
                            }
                        }
                    }
                    Err(err) => {
                        ui.set_slsk_status(err.to_string().into());
                    }
                }
            }
            Event::SlskCover(generation, index, pixels) if generation == self.slsk_gen => {
                if let Some(pixels) = pixels
                    && let Some(mut row) = self.slsk_model.row_data(index)
                {
                    row.cover = Image::from_rgba8(pixels);
                    self.slsk_model.set_row_data(index, row);
                }
            }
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
                        self.poll_slsk_downloads(tx);
                    }
                    Err(err) => ui.set_notice(format!("Couldn't start the download: {err}").into()),
                }
            }
            Event::SlskDownloads(generation, result) => {
                if generation == self.slsk_poll_gen
                    && let Ok(list) = result
                {
                    self.show_downloads(ui, tx, list);
                }
            }
            Event::SlskDownloadCover(url, art) => {
                if let Some(art) = art {
                    self.slsk_covers.insert(url, Image::from_rgba8(art));
                    self.poll_slsk_downloads(tx);
                }
            }
            Event::SlskJob(result) => {
                self.slsk_poll_gen += 1;
                if let Err(err) = result {
                    ui.set_notice(err.to_string().into());
                }
                self.poll_slsk_downloads(tx);
            }
            Event::Deleted(album_key, track_key, result) => match result {
                Ok(()) => {
                    if let Some(track_key) = track_key {
                        if let Some(list) = self.loaded_tracks.get_mut(&album_key) {
                            list.retain(|t| t.rating_key != track_key);
                        }
                        if ui.get_selected_key().as_str() == album_key
                            && let Some(list) = self.loaded_tracks.get(&album_key).cloned()
                        {
                            self.present_tracks(ui, list);
                        }
                        if !self.query.is_empty() {
                            let q = self.query.clone();
                            self.filter(&q);
                        }
                        self.save_tracks();
                        ui.set_notice("Song deleted from Plex.".into());
                    } else {
                        self.plex_albums.retain(|a| a.rating_key != album_key);
                        self.loaded_tracks.remove(&album_key);
                        self.artwork.remove(&album_key);
                        remove_cover_file(&album_key);
                        if ui.get_selected_key().as_str() == album_key {
                            self.close_album(ui);
                        }
                        self.save_albums();
                        self.save_tracks();
                        self.rebuild_library(ui);
                        ui.set_notice("Album deleted from Plex.".into());
                    }
                }
                Err(err) => {
                    ui.set_playback_error(format!("Delete failed: {err}").into());
                }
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
                                "No covers found for this album.".into()
                            } else {
                                "Click a cover to upload it to Plex and refresh it here.".into()
                            },
                        );
                        for (i, c) in self.cover_choices.iter().enumerate() {
                            let url = if c.preview.is_empty() { c.url.clone() } else { c.preview.clone() };
                            let tx = tx.clone();
                            thread::spawn(move || {
                                let art = hub::fetch_image_bytes(&url)
                                    .and_then(|bytes| decode_cover_at_size(&bytes, 160));
                                let _ = tx.send(Event::CoverPreview(generation, i, art));
                            });
                        }
                    }
                    Err(err) => ui.set_cover_picker_status(err.to_string().into()),
                }
            }
            Event::CoverPreview(generation, index, pixels) if generation == self.cover_picker_gen => {
                if let Some(pixels) = pixels
                    && let Some(mut row) = self.cover_model.row_data(index)
                {
                    row.art = Image::from_rgba8(pixels);
                    self.cover_model.set_row_data(index, row);
                }
            }
            Event::CoverApplied(album_key, result) => match result {
                Ok(bytes) => {
                    write_cover_file(&album_key, &bytes);
                    self.missing_art.remove(&album_key);
                    self.artwork.remove(&album_key);
                    if let Some(tile_art) = decode_cover(&bytes) {
                        let image = Image::from_rgba8(tile_art);
                        self.artwork.insert(album_key.clone(), image.clone());
                        if let Some(index) = self.album_row(&album_key)
                            && let Some(mut row) = self.album_model.row_data(index)
                        {
                            row.art = image;
                            self.album_model.set_row_data(index, row);
                        }
                    }
                    if let Some(hi) = decode_cover_at_size(&bytes, NOW_ART_SIZE) {
                        let image = Image::from_rgba8(hi);
                        if ui.get_selected_key().as_str() == album_key {
                            ui.set_selected_art(image.clone());
                        }
                        if self.art_album == album_key {
                            ui.set_playing_art(image);
                        }
                    }
                    self.track_art_changed = true;
                    ui.set_cover_picker_open(false);
                    ui.set_notice("Updated album cover on Plex!".into());
                }
                Err(err) => {
                    ui.set_cover_picker_status(format!("Couldn't update cover: {err}").into());
                }
            }
            Event::TracksLoaded(generation, tracks, replace) if generation == self.cache_generation => {
                let selected = ui.get_selected_key().to_string();
                let waiting = !self.loaded_tracks.contains_key(&selected);
                if replace {
                    self.loaded_tracks.retain(|key, _| key.starts_with("local-album:"));
                }
                for key in tracks.keys() {
                    self.tracks_pending.remove(key);
                }
                self.loaded_tracks.extend(tracks);
                if !self.query.is_empty() {
                    let query = self.query.clone();
                    self.filter(&query);
                }
                // Fill in the open album only if it was still loading.
                if waiting && let Some(tracks) = self.loaded_tracks.get(&selected).cloned() {
                    self.present_tracks(ui, tracks);
                }
                self.save_tracks();
            }
            Event::TracksLoaded(..) => {}
            Event::Jam(jam::Message::Status(text)) => ui.set_jam_status(text.into()),
            Event::Jam(jam::Message::Snapshot(snapshot, received)) => {
                self.publish_jam(ui, &snapshot);
                if std::mem::take(&mut self.jam_join_pending) {
                    ui.set_jam_status("".into());
                    // Join pressed before this arrived: play along if a jam is
                    // going, otherwise start it with your queue.
                    if jam_is_going(&snapshot) {
                        self.apply_jam(ui, tx, &snapshot, received, true);
                    } else {
                        self.push_jam(ui);
                    }
                } else {
                    self.apply_jam(ui, tx, &snapshot, received, false);
                }
                self.jam_snapshot = Some((snapshot, received));
            }
            Event::AudioDevices(default, all) => {
                self.default_device = default;
                self.audio_devices = all;
                self.publish_audio_devices(ui);
                self.follow_output(ui, tx);
            }
            Event::Lyrics(key, lines) => {
                self.lyrics_pending.remove(&key);
                let lines = lines.unwrap_or_else(|_| {
                    self.lyrics_failed.insert(key.clone());
                    None
                });
                let found = lines.is_some();
                self.lyrics_cache.insert(key.clone(), lines);
                if found {
                    let saved: HashMap<String, Vec<lyrics::Line>> = self
                        .lyrics_cache
                        .iter()
                        .filter_map(|(key, lines)| Some((key.clone(), lines.clone()?)))
                        .collect();
                    thread::spawn(move || {
                        if let (Some(path), Ok(bytes)) = (lyrics_path(), serde_json::to_vec(&saved)) {
                            let _ = cache::write_atomic(&path, &bytes);
                        }
                    });
                }
                if key == self.lyrics_key {
                    self.present_lyrics(ui);
                }
            }
            Event::PlayingArt(generation, pixels) if generation == self.generation => {
                if let Some(pixels) = pixels {
                    self.art_theme = sampled_theme(&pixels);
                    self.refresh_theme(ui);
                    ui.set_playing_art(Image::from_rgba8(pixels));
                    if let Some(track) = self.queue.get(self.current) {
                        self.art_album.clone_from(&track.parent_rating_key);
                    }
                }
            }
            Event::Prefetched(id, result) => {
                if let Some(prefetch) = &mut self.prefetch
                    && prefetch.id == id
                {
                    if let Some(generation) = prefetch.playback_generation {
                        self.prefetch = None;
                        self.receive(ui, tx, Event::Audio(generation, result));
                    } else if let Ok(audio) = result {
                        prefetch.audio = Some(audio);
                    } else {
                        self.prefetch_failed = Some((prefetch.key.clone(), Instant::now()));
                        self.prefetch = None;
                    }
                }
            }
            Event::SeekFinished(generation, error) if generation == self.generation => {
                self.seeking = false;
                // Let the position settle before comparing it with the jam's.
                self.jam_quiet_until = self.jam_quiet_until.max(Instant::now() + Duration::from_millis(600));
                if let Some(position) = self.pending_seek.take() {
                    self.seek(tx, position);
                } else if let Some(error) = error {
                    ui.set_playback_error(format!("Seek: {error}").into());
                }
            }
            Event::Audio(generation, result) if generation == self.generation => {
                self.loading = false;
                ui.set_track_loading(false);
                let result = result.and_then(|audio| {
                    let duration = audio.decoder.total_duration();
                    self.play(audio)?;
                    Ok(duration)
                });
                let in_jam = self.jam.as_ref().is_some_and(jam::Jam::joined);
                match result {
                    Ok(duration) => {
                        self.missing_skips = 0;
                        // It plays after all: share what you do with it again.
                        self.jam_failed = None;
                        self.audio_started(ui, tx, duration);
                    }
                    // In a jam, this app failing isn't a reason for everyone to
                    // pause or skip: wait for the jam's next song instead.
                    Err(err) if in_jam => {
                        self.forget_resume();
                        self.jam_failed = self.queue.get(self.current).map(|track| track.rating_key.clone());
                        ui.set_playback_error(
                            format!("Can't play this song here ({err}). You'll rejoin at the next song.").into(),
                        );
                    }
                    // Deleted from Plex since the library was saved: move on
                    // (but not round and round a queue of missing songs).
                    Err(err) if is_not_found(&err) || self.current_file_missing() => {
                        let place = if self.current_file_missing() { "on this computer" } else { "on Plex" };
                        self.forget_resume();
                        if let Some(track) = self.queue.get(self.current) {
                            let album = track.parent_rating_key.clone();
                            self.loaded_tracks.remove(&album);
                        }
                        self.missing_skips += 1;
                        let next = self.current + 1;
                        if self.missing_skips >= self.queue.len() || (next >= self.queue.len() && self.repeat_mode == 0) {
                            self.missing_skips = 0;
                            ui.set_playback_error(format!("These songs aren't {place} anymore.").into());
                        } else {
                            ui.set_notice(format!("That song isn't {place} anymore; skipped it.").into());
                            self.start(ui, tx, next % self.queue.len());
                        }
                    }
                    Err(err) => {
                        self.forget_resume();
                        ui.set_playback_error(format!("Playback: {err}").into());
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether the current song is a local file that was moved or deleted.
    fn current_file_missing(&self) -> bool {
        self.queue
            .get(self.current)
            .and_then(|track| track.local_path.as_ref())
            .is_some_and(|path| !path.exists())
    }

    /// Loads album tracks and loudness in the background: only what isn't saved yet,
    /// or everything after Refresh. Both are saved for the next run.
    fn sync_library(&mut self, plex: Plex, albums: &[Entry], tx: &Sender<Event>) {
        let all = std::mem::take(&mut self.reload_all_loudness);
        let wanted = self.data.preferences.plex_libraries.clone();
        let known: HashMap<String, Vec<Entry>> = self
            .loaded_tracks
            .iter()
            .filter(|(key, _)| !key.starts_with("local-album:"))
            .map(|(key, tracks)| (key.clone(), tracks.clone()))
            .collect();
        let albums = albums.to_vec();
        let (tx, generation) = (tx.clone(), self.cache_generation);
        thread::spawn(move || {
            let sender = tx.clone();
            let _ = plex.sync(&wanted, &albums, &known, all, |tracks| {
                let _ = sender.send(Event::TracksLoaded(generation, tracks, all));
            });
            if let Some(path) = loudness_path() {
                plex::save_loudness(&path);
            }
        });
    }

    /// Stall watchdog and keep-alive: reopens a song that's "playing" but hasn't
    /// moved for 12 seconds, and pings the server every 30 seconds while playing.
    fn watch_playback(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let playing = ui.get_playing() && !self.loading && !self.seeking;
        let position = ui.get_position();
        if !playing || (position - self.last_seen_position).abs() > 0.05 {
            self.last_seen_position = position;
            self.last_moved = Instant::now();
        } else if self.last_moved.elapsed() > Duration::from_secs(12)
            && self.stall_restarts < 3
            && self.current < self.queue.len()
        {
            self.last_moved = Instant::now();
            self.stall_restarts += 1;
            let restarts = self.stall_restarts;
            self.resume = Some((self.queue[self.current].rating_key.clone(), position));
            self.started_at = None;
            self.start(ui, tx, self.current);
            self.stall_restarts = restarts;
            ui.set_notice("Reconnecting…".into());
        }
        if playing && self.last_ping.elapsed() > Duration::from_secs(30) {
            self.last_ping = Instant::now();
            if let Some(plex) = self.plex.clone() {
                thread::spawn(move || {
                    plex.ping();
                });
            }
        }
    }

    /// Saves the Plex album list for the next launch (in the background).
    fn save_albums(&self) {
        let albums = self.plex_albums.clone();
        thread::spawn(move || {
            if let (Some(path), Ok(bytes)) = (albums_path(), serde_json::to_vec(&albums)) {
                let _ = cache::write_atomic(&path, &bytes);
            }
        });
    }

    /// Marks the album tracks to be saved (done at most every 30 seconds).
    fn save_tracks(&mut self) {
        self.tracks_dirty = true;
    }

    /// While the window has been hidden for a minute (Sonic in the tray), drops
    /// the cover images and hands unused memory back to Windows; they reload when
    /// the window opens. Also writes the track cache when it changed.
    fn idle_upkeep(&mut self, ui: &Sonic) {
        if self.tracks_dirty && self.last_tracks_save.elapsed() > Duration::from_secs(30) {
            self.tracks_dirty = false;
            self.last_tracks_save = Instant::now();
            self.write_tracks();
        }
        if window_on_screen(ui) {
            self.hidden_since = None;
            return;
        }
        let since = *self.hidden_since.get_or_insert_with(Instant::now);
        if self.memory_trimmed_at == Some(since) || since.elapsed() < Duration::from_secs(60) {
            return;
        }
        self.memory_trimmed_at = Some(since);
        self.artwork.clear();
        self.pending_art.clear();
        self.mosaics.borrow_mut().clear();
        for index in 0..self.album_model.row_count() {
            if let Some(mut row) = self.album_model.row_data(index)
                && row.art.size().width > 0
            {
                row.art = Image::default();
                self.album_model.set_row_data(index, row);
            }
        }
        ui.set_selected_art(Image::default());
        #[cfg(windows)]
        desktop::trim_memory();
    }

    /// Writes the track cache right away if it changed (on quit).
    fn write_tracks_now(&self) {
        if !self.tracks_dirty {
            return;
        }
        let tracks: HashMap<&String, &Vec<Entry>> =
            self.loaded_tracks.iter().filter(|(key, _)| !key.starts_with("local-album:")).collect();
        if let (Some(path), Ok(bytes)) = (tracks_path(), serde_json::to_vec(&tracks)) {
            let _ = cache::write_atomic(&path, &bytes);
        }
    }

    /// Saves the Plex album tracks for the next run (in the background).
    fn write_tracks(&self) {
        let tracks: HashMap<String, Vec<Entry>> = self
            .loaded_tracks
            .iter()
            .filter(|(key, _)| !key.starts_with("local-album:"))
            .map(|(key, tracks)| (key.clone(), tracks.clone()))
            .collect();
        thread::spawn(move || {
            if let (Some(path), Ok(bytes)) = (tracks_path(), serde_json::to_vec(&tracks)) {
                let _ = cache::write_atomic(&path, &bytes);
            }
        });
    }

    /// Addresses to try for the jam/music hub relay (same as listen-along).
    fn hub_candidates(&self) -> Vec<String> {
        jam::candidates(self.plex.as_ref().map(Plex::server), &self.data.preferences.jam_server)
    }

    fn poll_slsk_downloads(&mut self, tx: &Sender<Event>) {
        self.slsk_poll_at = Instant::now();
        let Some(plex) = self.plex.clone() else { return };
        let candidates = self.hub_candidates();
        if candidates.is_empty() {
            return;
        }
        let token = plex.account_token();
        let (tx, generation) = (tx.clone(), self.slsk_poll_gen);
        thread::spawn(move || {
            let _ = tx.send(Event::SlskDownloads(generation, hub::downloads(&candidates, &token)));
        });
    }

    fn show_downloads(&mut self, ui: &Sonic, tx: &Sender<Event>, list: Vec<hub::SlskDownload>) {
        for url in list.iter().map(|dl| &dl.cover).filter(|url| !url.is_empty()) {
            if !self.slsk_covers.contains_key(url) && self.slsk_covers_pending.insert(url.clone()) {
                let (url, tx) = (url.clone(), tx.clone());
                thread::spawn(move || {
                    let art = hub::fetch_image_bytes(&url).and_then(|bytes| decode_cover_at_size(&bytes, 96));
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
                status: dl.status.as_str().into(),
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
        ui.set_slsk_active(self.slsk_active as i32);
        ui.set_slsk_finished(list.iter().any(hub::SlskDownload::finished));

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

        // Something just ended: say so, and bring new music into the library.
        let ended: HashSet<String> = list.iter().filter(|dl| dl.finished()).map(|dl| dl.id.clone()).collect();
        if let Some(before) = self.slsk_ended.replace(ended) {
            let new: Vec<_> = list.iter().filter(|dl| dl.finished() && !before.contains(&dl.id)).collect();
            if let Some(dl) = new.first() {
                ui.set_notice(match dl.status.as_str() {
                    "failed" => format!("“{}” couldn't be downloaded", dl.title).into(),
                    "partial" => format!("Most of “{}” is in your library", dl.title).into(),
                    _ => format!("“{}” is in your library", dl.title).into(),
                });
            }
            if new.iter().any(|dl| dl.status != "failed")
                && let Some(plex) = self.plex.clone()
            {
                let (tx, wanted) = (tx.clone(), self.data.preferences.plex_libraries.clone());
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
        for track in self.loaded_tracks.values().flatten() {
            owned.add(true, &track.title, track.artist());
        }
        owned
    }

    /// Connects to the jam relay (watching who's listening) once Plex is up.
    fn start_jam(&mut self, plex: &Plex, tx: &Sender<Event>) {
        if self.jam.is_some() {
            return;
        }
        let preferences = &mut self.data.preferences;
        if preferences.jam_client.is_empty() {
            preferences.jam_client = jam::new_client_id();
        }
        let candidates = jam::candidates(Some(plex.server()), &preferences.jam_server);
        if candidates.is_empty() {
            return;
        }
        let tx = tx.clone();
        self.jam = Some(jam::Jam::start(
            candidates,
            plex.account_token(),
            preferences.jam_client.clone(),
            jam_name(&preferences.jam_name),
            preferences.jam_avatar.clone(),
            move |message| {
                let _ = tx.send(Event::Jam(message));
            },
        ));
    }

    fn publish_jam(&self, ui: &Sonic, snapshot: &jam::Snapshot) {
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

    /// Whether this app is playing (or loading a song it will play).
    fn jam_playing(&self, ui: &Sonic) -> bool {
        ui.get_playing() || (self.loading && !self.pause_after_start)
    }

    /// Stops listening along entirely (signing out, or a different account).
    fn end_jam(&mut self, ui: &Sonic) {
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

    /// Shares this app's queue and playback with the jam.
    fn push_jam(&mut self, ui: &Sonic) {
        let playing = self.jam_playing(ui);
        let Some(jam) = &self.jam else { return };
        let playback = jam::Playback {
            queue: self.queue.clone(),
            current: self.current,
            playing,
            position: ui.get_position(),
            ..Default::default()
        };
        self.jam_sig = (playback.keys(), self.current, playing);
        self.jam_pushed_at = Instant::now();
        jam.push(playback);
    }

    /// Plays what the jam plays: the same queue, the same song at the same spot,
    /// playing or paused to match.
    fn apply_jam(&mut self, ui: &Sonic, tx: &Sender<Event>, snapshot: &jam::Snapshot, received: Instant, force: bool) {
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
                self.scrobble(tx);
                self.stop_and_clear(ui);
            }
            self.jam_sig = (Vec::new(), 0, false);
            self.jam_quiet_until = Instant::now() + Duration::from_secs(3);
            return;
        }
        let keys = state.keys();
        let local: Vec<String> = self.queue.iter().map(|track| track.rating_key.clone()).collect();
        if local != keys {
            self.queue = state.queue.clone();
            // A shared queue: never wipe it just because someone plays an album.
            self.queue_edited = true;
            self.original_order.clear();
            self.publish_queue(ui);
        }
        let loaded = self.player.as_ref().is_some_and(|player| !player.sink.empty()) || self.loading;
        if state.current < self.queue.len() {
            let key = self.queue[state.current].rating_key.clone();
            let failed_here = self.jam_failed.as_ref() == Some(&key);
            if !failed_here {
                self.jam_failed = None;
            }
            if self.current != state.current || (!loaded && !failed_here) {
                self.jam_failed = None;
                self.resume = Some((key, position));
                self.resume_clock = Some(Instant::now());
                self.pause_after_start = !state.playing;
                self.started_at = None;
                self.start(ui, tx, state.current);
            } else if failed_here {
                // Can't play this one here; wait for the jam's next song.
            } else {
                if let Some(player) = &self.player {
                    if state.playing && player.sink.is_paused() {
                        player.sink.play();
                        ui.set_playing(true);
                    } else if !state.playing && !player.sink.is_paused() {
                        player.sink.pause();
                        ui.set_playing(false);
                    }
                }
                if !self.loading
                    && (ui.get_position() - position).abs() > 2.0
                    && let Ok(at) = Duration::try_from_secs_f32(position.max(0.0))
                {
                    self.seek(tx, at);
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

    /// Each tick while in a jam: share anything you changed (queue, song,
    /// play/pause, a seek), and stay in time with everyone.
    fn jam_tick(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let joined = self.jam.as_ref().is_some_and(jam::Jam::joined);
        let position = ui.get_position();
        let (seen, at, was_playing) = self.jam_seen;
        self.jam_seen = (position, Instant::now(), ui.get_playing());
        if !joined {
            self.jam_dirty = false;
            return;
        }
        let playing = self.jam_playing(ui);
        let sig = (self.queue.iter().map(|track| track.rating_key.clone()).collect::<Vec<_>>(), self.current, playing);
        // This app couldn't play the jam's song: that isn't news for everyone.
        if self.jam_failed.is_some()
            && self.jam_failed.as_deref() == self.queue.get(self.current).map(|track| track.rating_key.as_str())
        {
            self.jam_sig = sig;
            return;
        }
        // Loading or seeking moves the position on its own; that isn't a change,
        // but picking another song or pausing is.
        if self.loading || self.seeking {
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
        let seeked = (position - expected).abs() > 2.5;
        if sig != self.jam_sig || seeked {
            self.push_jam(ui);
            return;
        }
        self.correct_jam_drift(ui, tx);
    }

    /// Every 10 seconds, if this app has drifted more than a second from the
    /// jam (a slow load, a buffering hiccup), it quietly seeks back in line.
    fn correct_jam_drift(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        if self.jam_drift_checked.elapsed() < Duration::from_secs(10) || !ui.get_playing() {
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
        if !same_song || !state.playing {
            return;
        }
        let target = snapshot.position_now(*received);
        let position = ui.get_position();
        if (target - position).abs() > 1.0
            && target < ui.get_duration() - 2.0
            && let Ok(at) = Duration::try_from_secs_f32(target.max(0.0))
        {
            self.seek(tx, at);
            self.jam_seen = (target, Instant::now(), true);
        }
    }

    fn publish_audio_devices(&self, ui: &Sonic) {
        let mut names: Vec<slint::SharedString> = vec!["System default".into()];
        names.extend(self.audio_devices.iter().map(|name| slint::SharedString::from(name.as_str())));
        let chosen = &self.data.preferences.audio_device;
        let index = self.audio_devices.iter().position(|name| name == chosen).map_or(0, |i| i + 1);
        ui.set_audio_devices(ModelRc::new(VecModel::from(names)));
        ui.set_audio_device_index(index as i32);
    }

    /// Moves playback to the device it should be on (the chosen one if it's connected,
    /// otherwise the system default) when that's not where it is now.
    fn follow_output(&mut self, ui: &Sonic, tx: &Sender<Event>) {
        let chosen = &self.data.preferences.audio_device;
        let wanted = if !chosen.is_empty() && self.audio_devices.contains(chosen) {
            Some(chosen.clone())
        } else {
            self.default_device.clone()
        };
        if wanted.is_none() || self.player.is_none() || self.output_device == wanted {
            return;
        }
        let Some(player) = self.player.take() else { return };
        let busy = !player.sink.empty();
        drop(player);
        self.output_device = None;
        if !busy || self.current >= self.queue.len() {
            return;
        }
        // Restart the song on the new device where it was, playing or paused as before.
        self.resume = Some((self.queue[self.current].rating_key.clone(), ui.get_position()));
        self.pause_after_start = !ui.get_playing();
        // Don't count the switch as finishing the song for Last.fm.
        self.started_at = None;
        self.start(ui, tx, self.current);
    }

    fn audio_started(&mut self, ui: &Sonic, tx: &Sender<Event>, duration: Option<Duration>) {
        let resume_clock = self.resume_clock.take();
        if let Some((key, mut position)) = self.resume.take()
            && self
                .queue
                .get(self.current)
                .is_some_and(|track| track.rating_key == key)
        {
            // A jam kept playing while this loaded: catch up by the load time.
            if let Some(set_at) = resume_clock
                && !self.pause_after_start
            {
                position += set_at.elapsed().as_secs_f32();
            }
            if let Ok(at) = Duration::try_from_secs_f32(position.max(0.0)) {
                self.seek(tx, at);
            }
        }
        // The jump to the resume spot isn't a seek to share.
        self.jam_quiet_until = self.jam_quiet_until.max(Instant::now() + Duration::from_secs(1));
        let track = &mut self.queue[self.current];
        if track.duration == 0
            && let Some(duration) = duration
        {
            track.duration = duration.as_millis() as u64;
        }
        ui.set_duration(track.duration as f32 / 1000.0);
        ui.set_total(clock(track.duration / 1000).into());
        ui.set_playing(true);
        if std::mem::take(&mut self.pause_after_start) {
            if let Some(player) = &self.player {
                player.sink.pause();
            }
            ui.set_playing(false);
        }
        self.publish_queue(ui);
        self.started_at = Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
        if let Some(session) = self.fm_session.clone() {
            let track = self.queue[self.current].clone();
            let tx = tx.clone();
            let generation = self.fm_generation;
            thread::spawn(move || {
                if let Err(error) = session.now_playing(&track) {
                    let _ = tx.send(Event::FmError(generation, error.to_string()));
                }
            });
        }
    }

    fn album_row(&self, key: &str) -> Option<usize> {
        let index = self.lookup.get(key)?;
        self.visible.iter().position(|candidate| candidate == index)
    }

    fn seek(&mut self, tx: &Sender<Event>, position: Duration) {
        let Some(player) = self.player.as_ref().filter(|player| !player.sink.empty()) else {
            return;
        };
        if self.seeking {
            self.pending_seek = Some(position);
            return;
        }
        self.seeking = true;
        let sink = player.sink.clone();
        let tx = tx.clone();
        let generation = self.generation;
        let equalizer = self.equalizer.clone();
        thread::spawn(move || {
            // Fade out briefly first so the jump doesn't pop; the EQ fades back in after.
            equalizer.begin_seek();
            if !sink.is_paused() {
                thread::sleep(Duration::from_millis(20));
            }
            let error = sink.try_seek(position).err().map(|error| error.to_string());
            equalizer.end_seek();
            let _ = tx.send(Event::SeekFinished(generation, error));
        });
    }

    fn play(&mut self, audio: Audio) -> Result<()> {
        if self.player.is_none() {
            let (stream, device) = open_output(&self.data.preferences.audio_device)?;
            self.output_device = device;
            self.player = Some(Player {
                sink: Arc::new(Sink::connect_new(stream.mixer())),
                download: None,
                _stream: stream,
            });
        }
        let album = plex::album_neighbors(&self.queue, self.current);
        let level = audio.loudness.map_or(1.0, |l| l.gain(album));
        self.leveling_note = plex::leveling_note(audio.loudness, album);
        if let Some(player) = &mut self.player {
            player.download = audio.download;
            player
                .sink
                .set_volume(if self.muted { 0.0 } else { self.volume });
            player
                .sink
                .append(eq::Equalizer::new(audio.decoder, self.equalizer.clone()).with_level(level));
            player.sink.play();
        }
        Ok(())
    }
}

/// Your jam name, or a friendly default.
fn jam_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() { "Sonic listener".to_owned() } else { name.chars().take(40).collect() }
}

/// A jam picture (base64 JPEG) as an image; empty when there's none.
/// A playlist's own cover as an image, decoded once: the Playlists page is
/// rebuilt often (each album cover that loads may complete a mosaic).
fn custom_cover(bytes: &[u8]) -> Option<Image> {
    use std::hash::{Hash, Hasher};
    thread_local! {
        static DECODED: std::cell::RefCell<HashMap<u64, Option<Image>>> = std::cell::RefCell::new(HashMap::new());
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let key = hasher.finish();
    if let Some(image) = DECODED.with(|cache| cache.borrow().get(&key).cloned()) {
        return image;
    }
    let image = decode_cover(bytes).map(Image::from_rgba8);
    DECODED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(key, image.clone());
    });
    image
}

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

/// Where track loudness is saved between runs (next to the library data).
fn loudness_path() -> Option<PathBuf> {
    Some(library::path()?.with_file_name("loudness.json"))
}

/// Where the Plex album list is saved between runs (shown before Plex connects).
fn albums_path() -> Option<PathBuf> {
    Some(library::path()?.with_file_name("albums.json"))
}

/// Where saved lyrics live.
fn lyrics_path() -> Option<PathBuf> {
    Some(library::path()?.with_file_name("lyrics.json"))
}

/// Where album tracks are saved between runs.
fn tracks_path() -> Option<PathBuf> {
    Some(library::path()?.with_file_name("tracks.json"))
}

/// Writes panics to crash.log next to the library data, to find what went wrong.
fn log_panics(path: Option<PathBuf>) {
    let Some(path) = path else { return };
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let when = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let message = format!(
            "[{when}] Sonic {} panicked: {info}\n{}\n",
            env!("CARGO_PKG_VERSION"),
            std::backtrace::Backtrace::force_capture()
        );
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(message.as_bytes());
        }
        eprintln!("{message}");
    }));
}

/// Opens the named output device, or the system default when it's empty or gone.
/// Returns the stream and the name of the device it opened.
fn open_output(wanted: &str) -> Result<(OutputStream, Option<String>)> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    let host = rodio::cpal::default_host();
    if !wanted.is_empty()
        && let Some(device) = host
            .output_devices()
            .ok()
            .and_then(|mut devices| devices.find(|device| device.name().ok().as_deref() == Some(wanted)))
        && let Ok(mut stream) = open_device(device)
    {
        stream.log_on_drop(false);
        return Ok((stream, Some(wanted.to_owned())));
    }
    let device = host.default_output_device().context("No audio output device")?;
    let name = device.name().ok();
    let mut stream = open_device(device).context("Opening the default audio device")?;
    stream.log_on_drop(false);
    Ok((stream, name))
}

/// Opens a device with a roomier buffer (about 40 ms) than the system's tiny
/// default, so a moment of CPU contention doesn't run it dry and pop. Falls
/// back to the default size if the device won't take it.
fn open_device(device: rodio::cpal::Device) -> Result<OutputStream, rodio::StreamError> {
    const FRAMES: u32 = 2048;
    OutputStreamBuilder::from_device(device.clone())
        .and_then(|builder| {
            builder
                .with_buffer_size(rodio::cpal::BufferSize::Fixed(FRAMES))
                .open_stream()
        })
        .or_else(|_| OutputStreamBuilder::from_device(device).and_then(|b| b.open_stream()))
}

/// Watches the output devices and reports whenever the default or the list changes.
fn watch_audio_devices(tx: Sender<Event>) {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    thread::spawn(move || {
        let mut last = None;
        loop {
            let host = rodio::cpal::default_host();
            let default = host.default_output_device().and_then(|device| device.name().ok());
            let all: Vec<String> = host
                .output_devices()
                .map(|devices| devices.filter_map(|device| device.name().ok()).collect())
                .unwrap_or_default();
            let now = Some((default.clone(), all.clone()));
            if now != last {
                last = now;
                if tx.send(Event::AudioDevices(default, all)).is_err() {
                    return;
                }
            }
            thread::sleep(Duration::from_secs(2));
        }
    });
}

fn load_audio(plex: Option<Plex>, track: Entry, cancel: Arc<AtomicBool>) -> Result<Audio> {
    let loudness = match &track.local_path {
        Some(path) => local::loudness(path),
        None => plex.as_ref().and_then(|plex| plex.loudness(&track)),
    };
    // From the disk cache when it's there; otherwise streamed with reconnecting,
    // jumping on seek and saving to the cache.
    let (input, length, download) = stream::open_track(plex, &track, cancel)?;
    let input: Box<dyn AudioInput> = Box::new(input);
    let mut decoder = Decoder::builder()
        .with_data(std::io::BufReader::new(input))
        .with_seekable(true);
    if let Some(length) = length {
        decoder = decoder.with_byte_len(length);
    }
    Ok(Audio {
        decoder: prebuffer::Prebuffer::new(decoder.build().context("Decoding audio")?),
        download,
        loudness,
    })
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

/// How long to wait before preloading a song again after it failed.
const PRELOAD_RETRY: Duration = Duration::from_secs(20);

/// The largest cover (per side) that's opened: big scans in local files are fine,
/// but nothing that could use up the memory.
const MAX_COVER_SIDE: u32 = 6000;

/// Album covers in grids and lists. Kept higher-res so HiDPI and large tiles stay
/// crisp; Now Playing & the sidebar album view decode up to `NOW_ART_SIZE`.
const THUMB_SIZE: u32 = 640;
const NOW_ART_SIZE: u32 = 1200;

/// The album grid's tile size and corner radius in physical pixels. Grid covers
/// are decoded to exactly this, corners already rounded, so drawing them while
/// scrolling is a plain copy: no resizing or clipping on every frame.
static TILE_PX: AtomicU32 = AtomicU32::new(240);
static TILE_RADIUS_PX: AtomicU32 = AtomicU32::new(21);

fn covers_dir() -> Option<PathBuf> {
    Some(library::path()?.with_file_name("covers"))
}

fn cover_file(key: &str) -> Option<PathBuf> {
    let name: String = key.chars().filter(char::is_ascii_alphanumeric).collect();
    if name.is_empty() {
        return None;
    }
    Some(covers_dir()?.join(format!("{name}.jpg")))
}

fn write_cover_file(key: &str, bytes: &[u8]) {
    if let Some(path) = cover_file(key) {
        let _ = cache::write_atomic(&path, bytes);
    }
}

fn remove_cover_file(key: &str) {
    if let Some(path) = cover_file(key) {
        let _ = std::fs::remove_file(path);
    }
}

fn clear_cover_cache() {
    if let Some(dir) = covers_dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn cached_or_plex_cover_bytes(plex: Option<&Plex>, key: &str, thumb: &str) -> Option<Vec<u8>> {
    if let Some(path) = cover_file(key)
        && let Ok(bytes) = std::fs::read(&path)
        && !bytes.is_empty()
    {
        return Some(bytes);
    }
    let plex = plex?;
    if thumb.is_empty() {
        return None;
    }
    let bytes = cover_bytes(plex, thumb, NOW_ART_SIZE)?;
    write_cover_file(key, &bytes);
    Some(bytes)
}

fn cached_or_plex_cover(plex: Option<&Plex>, key: &str, thumb: &str) -> Option<Art> {
    decode_cover(&cached_or_plex_cover_bytes(plex, key, thumb)?)
}

fn cached_or_plex_cover_at_size(plex: Option<&Plex>, key: &str, thumb: &str, size: u32) -> Option<Art> {
    decode_cover_at_size(&cached_or_plex_cover_bytes(plex, key, thumb)?, size)
}

fn cover_bytes(plex: &Plex, thumb: &str, size: u32) -> Option<Vec<u8>> {
    let size_query = size.to_string();
    let response = plex
        .request("/photo/:/transcode")
        .ok()?
        .query(&[
            ("url", thumb),
            ("width", size_query.as_str()),
            ("height", size_query.as_str()),
            ("minSize", "0"),
            ("upscale", "0"),
        ])
        .timeout(Duration::from_secs(12))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let mut data = Vec::new();
    response.take(8 * 1024 * 1024).read_to_end(&mut data).ok()?;
    Some(data)
}

/// A grid cover: exactly tile-sized and square, with rounded corners.
fn decode_cover(data: &[u8]) -> Option<Art> {
    let size = TILE_PX.load(Ordering::Relaxed).clamp(48, 1024);
    let radius = TILE_RADIUS_PX.load(Ordering::Relaxed) as f32;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_SIDE);
    limits.max_image_height = Some(MAX_COVER_SIDE);
    reader.limits(limits);
    let mut pixels = reader
        .decode()
        .ok()?
        .resize_to_fill(size, size, image::imageops::FilterType::Triangle)
        .into_rgba8();
    round_corners(&mut pixels, radius);
    Some(SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height()))
}

/// Makes the corners transparent along a circle of `radius` (antialiased).
fn round_corners(image: &mut image::RgbaImage, radius: f32) {
    let (width, height) = image.dimensions();
    let radius = radius.min(width.min(height) as f32 / 2.0);
    if radius < 1.0 {
        return;
    }
    let reach = radius.ceil() as u32;
    for y in 0..reach.min(height) {
        for x in 0..reach.min(width) {
            // Distance from the corner circle's centre, for this pixel's centre.
            let (dx, dy) = (radius - (x as f32 + 0.5), radius - (y as f32 + 0.5));
            let coverage = (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if coverage >= 1.0 || dx < 0.0 || dy < 0.0 {
                continue;
            }
            for (px, py) in [(x, y), (width - 1 - x, y), (x, height - 1 - y), (width - 1 - x, height - 1 - y)] {
                let pixel = image.get_pixel_mut(px, py);
                pixel.0[3] = (pixel.0[3] as f32 * coverage).round() as u8;
            }
        }
    }
}

fn decode_cover_at_size(data: &[u8], size: u32) -> Option<Art> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_SIDE);
    limits.max_image_height = Some(MAX_COVER_SIDE);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let pixels = if image.width().max(image.height()) > size {
        image
            // Triangle is several times faster than Lanczos and looks the same when shrinking.
            .resize(size, size, image::imageops::FilterType::Triangle)
            .into_rgba8()
    } else {
        image.into_rgba8()
    };
    Some(SharedPixelBuffer::clone_from_slice(
        pixels.as_raw(),
        pixels.width(),
        pixels.height(),
    ))
}

fn local_entries(paths: impl IntoIterator<Item = PathBuf>) -> Vec<Entry> {
    paths
        .into_iter()
        .filter_map(|path| {
            let local_path = path.canonicalize().ok()?;
            if !local_path.is_file() {
                return None;
            }
            Entry::local(local_path)
        })
        .collect()
}

fn track_art_key(track: &Entry) -> String {
    if !track.parent_rating_key.is_empty() {
        track.parent_rating_key.clone()
    } else if !track.parent_title.is_empty() {
        format!(
            "album:{:?}:{:?}",
            track.parent_title, track.grandparent_title
        )
    } else {
        track.rating_key.clone()
    }
}

/// Row sizes (visual height, gap below) for one queue presentation, in logical pixels.
struct QueueLayout {
    header: (i32, i32),
    grouped_row: (i32, i32),
    single_row: (i32, i32),
    group_gap: i32,
    /// The Queue page stops grouping when an album appears in more than one run.
    flatten_repeats: bool,
}

/// Matches the original Queue page: 48px album header + 9px, 36px rows 4px apart,
/// 52px single rows, 21px between groups.
const QUEUE_PAGE: QueueLayout = QueueLayout {
    header: (48, 9),
    grouped_row: (36, 4),
    single_row: (52, 21),
    group_gap: 21,
    flatten_repeats: true,
};

/// Sidebar mini queue: a little tighter than the original (40px header + 4px,
/// 32px rows 2px apart, 44px single rows, 10px between groups).
const QUEUE_SIDEBAR: QueueLayout = QueueLayout {
    header: (40, 4),
    grouped_row: (32, 2),
    single_row: (44, 10),
    group_gap: 10,
    flatten_repeats: false,
};

fn queue_lines(tracks: &[QueueTrack], current: usize) -> Vec<QueueLine> {
    layout_queue(tracks, current, &QUEUE_PAGE)
}

fn sidebar_lines(tracks: &[QueueTrack], current: usize) -> Vec<QueueLine> {
    layout_queue(tracks, current, &QUEUE_SIDEBAR)
}

fn layout_queue(tracks: &[QueueTrack], current: usize, layout: &QueueLayout) -> Vec<QueueLine> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut seen = HashSet::new();
    let mut repeated = false;
    let mut index = current;
    while let Some(track) = tracks.get(index) {
        let start = index;
        index += 1;
        while tracks
            .get(index)
            .is_some_and(|next| next.album_key == track.album_key)
        {
            index += 1;
        }
        repeated |= !seen.insert(track.album_key.as_str());
        runs.push((start, index));
    }
    let flat = layout.flatten_repeats && repeated;
    let line =
        |index: i32, (height, gap): (i32, i32), grouped, track: &QueueTrack, number| QueueLine {
            index,
            height: height + gap,
            gap,
            grouped,
            track: track.clone(),
            number,
        };
    let mut lines = Vec::with_capacity(tracks.len().saturating_sub(current) + runs.len());
    for (start, end) in runs {
        let grouped = !flat && end - start > 1;
        if grouped {
            lines.push(line(-1, layout.header, true, &tracks[start], 0));
        }
        for (index, track) in tracks.iter().enumerate().take(end).skip(start) {
            let number = if track.number > 0 {
                track.number
            } else {
                (index - start + 1) as i32
            };
            let size = match (grouped, flat) {
                (true, _) if index + 1 == end => (layout.grouped_row.0, layout.group_gap),
                (true, _) => layout.grouped_row,
                // A repeated-album queue is one flat list with 4px gaps, like the original.
                (false, true) => (layout.single_row.0, 4),
                (false, false) => layout.single_row,
            };
            lines.push(line(index as i32, size, grouped, track, number));
        }
    }
    lines
}

fn queue_drop_index(lines: impl IntoIterator<Item = QueueLine>, from: i32, distance: f32) -> i32 {
    let mut centers = Vec::new();
    let mut position = 0.0;
    let mut origin = None;
    for line in lines {
        let center = position + line.height as f32 / 2.0;
        position += line.height as f32;
        if line.index < 0 {
            continue;
        }
        if line.index == from {
            origin = Some(center);
        }
        centers.push((line.index, center));
    }
    let Some(origin) = origin else {
        return from;
    };
    centers
        .into_iter()
        .min_by(|(_, a), (_, b)| {
            (a - origin - distance)
                .abs()
                .total_cmp(&(b - origin - distance).abs())
        })
        .map(|(index, _)| index)
        .unwrap_or(from)
}

fn track_model(tracks: &[Entry]) -> ModelRc<Track> {
    ModelRc::new(VecModel::from(
        tracks
            .iter()
            .map(|track| Track {
                key: track.rating_key.as_str().into(),
                number: track.index as i32,
                title: track.title.as_str().into(),
                time: clock(track.duration / 1000).into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn parse_theme(value: &str) -> Option<[u8; 3]> {
    let value = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if !value.is_ascii() {
        return None;
    }
    match value.len() {
        3 => {
            let mut rgb = [0; 3];
            for (i, byte) in rgb.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&value[i..i + 1], 16).ok()? * 17;
            }
            Some(rgb)
        }
        6 => Some([
            u8::from_str_radix(&value[..2], 16).ok()?,
            u8::from_str_radix(&value[2..4], 16).ok()?,
            u8::from_str_radix(&value[4..], 16).ok()?,
        ]),
        _ => None,
    }
}

/// Background, surface, border, hover, selected, text, muted, accent, accent text, accent ink.
type PaletteColors = [[u8; 3]; 10];

#[derive(Default)]
struct ThemeFade {
    timer: Rc<Timer>,
    displayed: Rc<std::cell::Cell<Option<PaletteColors>>>,
}

fn apply_palette(ui: &Sonic, colors: PaletteColors) {
    let [
        bg,
        surface,
        border,
        hover,
        selected,
        text,
        muted,
        accent,
        accent_text,
        accent_ink,
    ] = colors.map(color);
    let palette = ui.global::<Palette>();
    palette.set_background(bg);
    palette.set_panel(surface);
    palette.set_surface(surface);
    palette.set_border(border);
    palette.set_hover(hover);
    palette.set_selected(selected);
    palette.set_text(text);
    palette.set_muted(muted);
    palette.set_accent(accent);
    palette.set_accent_text(accent_text);
    palette.set_accent_ink(accent_ink);
}

/// Tiles up to four covers 2x2 (1 cover is used as is; 2 or 3 repeat to fill the grid).
fn mosaic(covers: &[&Image]) -> Option<Image> {
    const TILE: u32 = 240;
    let tiles: Vec<image::RgbaImage> = covers
        .iter()
        .filter_map(|cover| {
            let pixels = cover.to_rgba8()?;
            let source = image::RgbaImage::from_raw(
                pixels.width(),
                pixels.height(),
                pixels.as_bytes().to_vec(),
            )?;
            // Center-crop to a square, then scale to one tile.
            let side = source.width().min(source.height());
            let square = image::imageops::crop_imm(
                &source,
                (source.width() - side) / 2,
                (source.height() - side) / 2,
                side,
                side,
            )
            .to_image();
            Some(image::imageops::resize(
                &square,
                TILE,
                TILE,
                image::imageops::FilterType::Triangle,
            ))
        })
        .collect();
    if tiles.len() == 1 {
        return Some(covers[0].clone());
    }
    let order: [usize; 4] = match tiles.len() {
        2 => [0, 1, 1, 0],
        3 => [0, 1, 2, 0],
        4 => [0, 1, 2, 3],
        _ => return None,
    };
    let mut canvas = image::RgbaImage::new(TILE * 2, TILE * 2);
    for (slot, &tile) in order.iter().enumerate() {
        let (x, y) = ((slot as u32 % 2) * TILE, (slot as u32 / 2) * TILE);
        image::imageops::replace(&mut canvas, &tiles[tile], i64::from(x), i64::from(y));
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        canvas.as_raw(),
        canvas.width(),
        canvas.height(),
    );
    Some(Image::from_rgba8(buffer))
}

fn color(rgb: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2])
}

fn mix(a: [u8; 3], b: [u8; 3], strength: f32) -> [u8; 3] {
    std::array::from_fn(|i| (a[i] as f32 * (1.0 - strength) + b[i] as f32 * strength).round() as u8)
}

fn search_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '_' | '.' | ',' | '\'' | '"')
}

fn library_matches(query: &[&str], value: &str) -> bool {
    let normalized = value
        .to_lowercase()
        .chars()
        .filter(|&ch| !search_separator(ch))
        .collect::<String>();
    query.iter().all(|part| normalized.contains(part))
}

fn to_hsl(rgb: [u8; 3]) -> [f64; 3] {
    let [r, g, b] = rgb.map(|component| f64::from(component) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = (max + min) / 2.0;
    let range = max - min;
    if range == 0.0 {
        return [0.0, 0.0, lightness];
    }
    let saturation = if lightness > 0.5 {
        range / (2.0 - max - min)
    } else {
        range / (max + min)
    };
    let hue = if max == r {
        ((g - b) / range).rem_euclid(6.0)
    } else if max == g {
        (b - r) / range + 2.0
    } else {
        (r - g) / range + 4.0
    };
    [hue * 60.0, saturation, lightness]
}

fn from_hsl(hue: f64, saturation: f64, lightness: f64) -> [u8; 3] {
    let a = saturation * lightness.min(1.0 - lightness);
    [0.0, 8.0, 4.0].map(|offset| {
        let k = (offset + hue / 30.0) % 12.0;
        let component = lightness - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (component * 255.0).round() as u8
    })
}

fn luminance(rgb: [u8; 3]) -> f32 {
    let [r, g, b] = rgb.map(|x| {
        let x = f32::from(x) / 255.0;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

struct ThemeColors {
    surface: [u8; 3],
    border: [u8; 3],
    hover: [u8; 3],
    selected: [u8; 3],
    text: [u8; 3],
    muted: [u8; 3],
    accent: [u8; 3],
    accent_text: [u8; 3],
    accent_ink: [u8; 3],
}

fn contrast(first: [u8; 3], second: [u8; 3]) -> f32 {
    let (a, b) = (luminance(first), luminance(second));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn contrast_color(
    preferred: [u8; 3],
    fallback: [u8; 3],
    backgrounds: &[[u8; 3]],
    minimum: f32,
) -> [u8; 3] {
    // Keep the theme tint where possible and only move as far as needed.
    (0..=100)
        .map(|step| mix(preferred, fallback, step as f32 / 100.0))
        .find(|&candidate| {
            backgrounds
                .iter()
                .all(|&bg| contrast(candidate, bg) >= minimum)
        })
        .unwrap_or(fallback)
}

fn theme_colors(bg: [u8; 3], text_mode: i32) -> ThemeColors {
    const LIGHT_TEXT: [u8; 3] = [232, 238, 244];
    const DARK_TEXT: [u8; 3] = [26, 34, 52];
    let [hue, saturation, lightness] = to_hsl(bg);
    // A narrow, subtle range: surfaces and borders sit close to the page, and the
    // accent (selected and active states) is only a gentle step away from it.
    let step = |amount: f64| if lightness > 0.55 { -amount } else { amount };
    let original_surface = from_hsl(hue, saturation, (lightness + step(0.06)).clamp(0.06, 0.94));
    let border = from_hsl(hue, saturation, (lightness + step(0.08)).clamp(0.10, 0.90));
    let accent = from_hsl(
        hue,
        (saturation + 0.06).min(0.60),
        (lightness + step(0.15)).clamp(0.16, 0.84),
    );
    let light = match text_mode {
        1 => true,
        2 => false,
        _ => luminance(bg) < 0.45 && contrast([255; 3], bg) >= 4.5,
    };
    let (preferred, muted_base, extreme) = if light {
        (LIGHT_TEXT, [156, 168, 184], [255; 3])
    } else {
        (DARK_TEXT, [74, 85, 104], [0; 3])
    };
    let text = if text_mode == 0 {
        contrast_color(preferred, extreme, &[bg], 4.5)
    } else {
        preferred
    };
    let readable_surface = |candidate| {
        if text_mode == 0 {
            contrast_color(candidate, bg, &[text], 4.5)
        } else {
            candidate
        }
    };
    let surface = readable_surface(original_surface);
    let hover = readable_surface(border);
    // Selected rows and buttons: the same hue as the surfaces, just a small step brighter.
    let selected = readable_surface(from_hsl(
        hue,
        saturation,
        (lightness + step(0.10)).clamp(0.10, 0.90),
    ));
    let backgrounds = [bg, surface, hover, selected];
    let muted = if text_mode == 0 {
        contrast_color(muted_base, text, &backgrounds, 4.5)
    } else {
        muted_base
    };
    let accent_extreme = if contrast([255; 3], accent) >= contrast([0; 3], accent) {
        [255; 3]
    } else {
        [0; 3]
    };
    ThemeColors {
        surface,
        border,
        hover,
        selected,
        text,
        muted,
        accent,
        accent_text: contrast_color(text, accent_extreme, &[accent], 4.5),
        accent_ink: contrast_color(accent, text, &backgrounds, 4.5),
    }
}

fn sampled_theme(image: &Art) -> Option<[u8; 3]> {
    let source =
        image::RgbaImage::from_raw(image.width(), image.height(), image.as_bytes().to_vec())?;
    let sample = image::imageops::resize(&source, 64, 64, image::imageops::FilterType::Triangle);
    let mut buckets = [[0u32; 4]; 4096];
    for image::Rgba([r, g, b, a]) in sample.pixels().copied() {
        if a < 128 {
            continue;
        }
        let key = (usize::from(r >> 4) << 8) | (usize::from(g >> 4) << 4) | usize::from(b >> 4);
        let bucket = &mut buckets[key];
        bucket[0] += 1;
        bucket[1] += u32::from(r);
        bucket[2] += u32::from(g);
        bucket[3] += u32::from(b);
    }
    let average = |bucket: &[u32; 4]| -> [u8; 3] {
        let count = bucket[0].max(1);
        std::array::from_fn(|channel| ((bucket[channel + 1] + count / 2) / count) as u8)
    };
    // Equal counts keep the first bucket, matching the original numeric key order.
    let dominant = buckets.iter().rev().max_by_key(|bucket| bucket[0])?;
    if dominant[0] == 0 {
        return None;
    }
    // Prefer the most striking color that still covers a real part of the cover:
    // weight each color by how much of the art it fills and by its vividness,
    // skipping near-black and near-white pixels that read as grey.
    let total: u32 = buckets.iter().map(|bucket| bucket[0]).sum();
    let vivid = buckets
        .iter()
        .filter(|bucket| bucket[0] * 200 >= total)
        .map(|bucket| {
            let color = average(bucket);
            let max = color.iter().copied().max().unwrap_or(0);
            let min = color.iter().copied().min().unwrap_or(0);
            let chroma = f64::from(max - min) / 255.0;
            let usable = max > 40 && min < 225;
            let score = if usable {
                f64::from(bucket[0]).sqrt() * chroma.powi(2)
            } else {
                0.0
            };
            (score, chroma, color)
        })
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let (vivid, [hue, saturation, lightness]) = match vivid {
        Some((_, chroma, color)) if chroma >= 0.22 => (true, to_hsl(color)),
        // Black-and-white or muted art: keep its dominant tone.
        _ => (false, to_hsl(average(dominant))),
    };
    // Album themes stay dark and subtle: a deep, softened version of the color,
    // so every album lands in a similar, calm range.
    let saturation = if vivid {
        (saturation * 0.5).clamp(0.22, 0.42)
    } else {
        saturation.min(0.3)
    };
    Some(from_hsl(
        hue,
        saturation.min(0.4),
        lightness.clamp(0.09, 0.15),
    ))
}

fn window_on_screen(ui: &Sonic) -> bool {
    #[cfg(windows)]
    return desktop::window_shown(ui);
    #[cfg(not(windows))]
    return !ui.window().is_minimized();
}

/// Where the window is now, or None while there's nothing worth remembering
/// (hidden, minimized or not created yet).
fn window_place(ui: &Sonic, last: Option<library::WindowPlace>) -> Option<library::WindowPlace> {
    let window = ui.window();
    #[cfg(windows)]
    if !desktop::window_created(ui) {
        return None;
    }
    let size = window.size();
    if !window_on_screen(ui) || size.width == 0 || size.height == 0 {
        return None;
    }
    if window.is_maximized() {
        return Some(library::WindowPlace { maximized: true, ..last.unwrap_or_default() });
    }
    let position = window.position();
    Some(library::WindowPlace {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
        maximized: false,
    })
}

/// Puts the window back where it was. Call before it is first shown; maximizing
/// has to wait until it's on screen, or it is drawn at its unmaximized size.
fn restore_window(ui: &Sonic, place: library::WindowPlace) {
    let window = ui.window();
    // Zero when the window has only ever been seen maximized.
    if place.width > 0 && place.height > 0 {
        window.set_size(slint::PhysicalSize::new(place.width, place.height));
        // Elsewhere the desktop places windows itself.
        #[cfg(windows)]
        if desktop::on_a_monitor(&place) {
            window.set_position(slint::PhysicalPosition::new(place.x, place.y));
        }
    }
}

fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn main() -> Result<()> {
    #[cfg(windows)]
    let Some(instance) = desktop::Instance::acquire()? else {
        return Ok(());
    };
    update::start();
    // The lighter CPU renderer unless GPU drawing is turned on in Settings.
    if !library::load().is_ok_and(|data| data.preferences.gpu_rendering) {
        let _ = slint::BackendSelector::new().renderer_name("software".into()).select();
    }
    let ui = Sonic::new()?;
    let (data, can_save) = match library::load() {
        Ok(data) => (data, true),
        Err(error) => match library::set_aside_damaged(&error) {
            Some(aside) => {
                ui.set_playback_error(
                    format!("Your saved data was damaged, so Sonic started fresh. The old file is kept at {}", aside.display())
                        .into(),
                );
                (LibraryData::default(), true)
            }
            None => {
                ui.set_playback_error(format!("Couldn't read your saved data: {error}").into());
                (LibraryData::default(), false)
            }
        },
    };
    let preferences = data.preferences.clone();
    ui.set_theme_value(preferences.theme.as_str().into());
    ui.set_text_mode(preferences.text_mode.clamp(0, 2));
    ui.set_font_index(preferences.font.clamp(0, 5));
    ui.set_normalizer_enabled(preferences.normalizer);
    ui.set_online_lyrics(preferences.online_lyrics);
    ui.set_close_to_tray(preferences.close_to_tray);
    ui.set_gpu_rendering(preferences.gpu_rendering);
    ui.set_jam_name(preferences.jam_name.as_str().into());
    ui.set_jam_server(preferences.jam_server.as_str().into());
    ui.set_jam_avatar(avatar_image(&preferences.jam_avatar));
    ui.set_has_tray(cfg!(windows));
    #[cfg(windows)]
    desktop::set_close_to_tray(preferences.close_to_tray);
    ui.set_plex_address(preferences.plex_address.as_str().into());
    if let Some(path) = loudness_path() {
        plex::restore_loudness(&path);
    }
    log_panics(library::path().map(|path| path.with_file_name("crash.log")));
    // Songs played or preloaded are kept here (up to 5 GB, oldest removed first).
    if let Some(dir) = library::path().map(|path| path.with_file_name("audio")) {
        cache::init(dir, 5 * 1024 * 1024 * 1024);
    }
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_eq_preset_index(preferences.eq_preset.clamp(0, 6));
    ui.set_discord_id(preferences.discord_id.as_str().into());
    ui.set_discord_image(preferences.discord_image.as_str().into());
    ui.set_auto_art_theme(preferences.auto_art_theme);
    // The first native prototype used a 168 px default. Migrate that default to the
    // original Sonic sidebar while retaining explicitly resized widths.
    let sidebar = if preferences.sidebar == 168.0 {
        260.0
    } else {
        preferences.sidebar
    };
    ui.set_sidebar_width(sidebar.clamp(200.0, 420.0));
    ui.set_track_panel_width(preferences.track_panel.clamp(190.0, 335.0));
    ui.set_layout_locked(preferences.lock_layout);
    ui.set_list_mode(preferences.list_view);
    ui.set_local_enabled(preferences.local_enabled);
    if let Ok(folder) = local::folder() {
        ui.set_local_folder(folder.display().to_string().into());
    }
    ui.set_streaming_local(preferences.streaming_local.clamp(0, 3));
    ui.set_streaming_remote(preferences.streaming_remote.clamp(0, 3));
    ui.set_shuffled(preferences.shuffled);
    ui.set_repeat_mode(preferences.repeat_mode.clamp(0, 2));
    let model = Rc::new(VecModel::default());
    let songs = Rc::new(VecModel::default());
    ui.set_song_hits(ModelRc::from(songs.clone()));
    let album_rows = Rc::new(VecModel::default());
    ui.set_album_rows(ModelRc::from(album_rows.clone()));
    ui.set_albums(ModelRc::from(model.clone()));
    let slsk_model = Rc::new(VecModel::default());
    let slsk_dl_model = Rc::new(VecModel::default());
    let cover_model = Rc::new(VecModel::default());
    ui.set_slsk_results(ModelRc::from(slsk_model.clone()));
    ui.set_slsk_downloads(ModelRc::from(slsk_dl_model.clone()));
    ui.set_cover_choices(ModelRc::from(cover_model.clone()));
    let state = Rc::new(RefCell::new(State {
        slsk_gen: 0,
        slsk_items: Vec::new(),
        slsk_poll_at: Instant::now(),
        slsk_poll_gen: 0,
        slsk_asked: HashMap::new(),
        slsk_active: 0,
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
        last_page: -1,
        resume: None,
        output_device: None,
        default_device: None,
        audio_devices: Vec::new(),
        pause_after_start: false,
        tracks_dirty: false,
        last_tracks_save: Instant::now(),
        hidden_since: None,
        memory_trimmed_at: None,
        leveling_note: String::new(),
        art_album: String::new(),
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
        resume_clock: None,
        missing_skips: 0,
        queue_ended: false,
        reload_all_loudness: false,
        last_moved: Instant::now(),
        last_seen_position: 0.0,
        stall_restarts: 0,
        last_ping: Instant::now(),
        mosaics: RefCell::new(HashMap::new()),
        theme_fade: ThemeFade::default(),
        lyrics_key: String::new(),
        lyrics: Vec::new(),
        lyrics_cache: HashMap::new(),
        lyrics_pending: HashSet::new(),
        lyrics_failed: HashSet::new(),
        lyrics_chars: 34,
        lyric_index: -1,
        plex: None,
        data,
        equalizer: Arc::new(eq::Settings::default()),
        eq_gains: preferences.eq_gains.map(|gain| gain.clamp(-12.0, 12.0)),
        eq_preamp: preferences.eq_preamp.clamp(-12.0, 12.0),
        can_save,
        // The last song's album theme, until its cover is loaded again.
        art_theme: preferences.art_theme,
        fm_generation: 0,
        fm_busy: false,
        fm_pending: None,
        fm_session: None,
        listened: Duration::ZERO,
        started_at: None,
        last_tick: Instant::now(),
        last_save: Instant::now(),
        playback_restored: false,
        window: preferences.window,
        was_playing: false,
        query: String::new(),
        albums: Vec::new(),
        plex_albums: Vec::new(),
        local_albums: Vec::new(),
        local_scan: 0,
        album_sort: 2,
        album_group: 0,
        album_columns: 1,
        album_rows,
        local_only: false,
        loaded_tracks: HashMap::new(),
        tracks_pending: HashSet::new(),
        songs,
        lookup: HashMap::new(),
        visible: Vec::new(),
        album_model: model,
        artwork: HashMap::new(),
        pending_art: HashSet::new(),
        cache_generation: 0,
        missing_art: HashSet::new(),
        track_art_changed: false,
        tracks: Vec::new(),
        queue: Vec::new(),
        queue_edited: false,
        current: 0,
        original_order: Vec::new(),
        history: Vec::new(),
        history_cursor: None,
        shuffled: preferences.shuffled,
        repeat_mode: preferences.repeat_mode.clamp(0, 2),
        loading: false,
        muted: preferences.muted,
        generation: 0,
        seeking: false,
        pending_seek: None,
        cancel_audio: Arc::new(AtomicBool::new(false)),
        prefetch: None,
        prefetch_id: 0,
        prefetch_failed: None,
        on_screen: HashSet::new(),
        handoff: None,
        player: None,
        volume: preferences.volume.clamp(0.0, 1.0),
    }));
    state.borrow().publish_playlists(&ui);
    state.borrow().publish_eq(&ui);
    state
        .borrow()
        .equalizer
        .set_normalizer(preferences.normalizer);
    state.borrow().refresh_theme(&ui);
    state.borrow().apply_volume(&ui);
    let (tx, rx) = mpsc::channel();
    {
        ui.set_local_picker(true);
        ui.on_open_files({
            let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let paths = rfd::FileDialog::new()
                    .set_title("Open audio in Sonic")
                    .add_filter(
                        "Audio",
                        &["mp3", "flac", "wav", "m4a", "aac", "opus", "ogg", "aiff", "aif"],
                    )
                    .pick_files();
                if let Some(paths) = paths {
                    let tracks = local_entries(paths);
                    if tracks.is_empty() {
                        ui.set_notice("Couldn't open those files.".into());
                        return;
                    }
                    state.borrow_mut().load_queue(&ui, &tx, tracks, 0);
                    ui.set_page(2);
                }
            }
        });
    }

    ui.on_sign_in({
        let state = state.clone();
        let weak = ui.as_weak();
        let tx = tx.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_connecting(true);
            ui.set_status("Approve Sonic in the Plex sign-in window…".into());
            let tx = tx.clone();
            let wanted = state.borrow().data.preferences.plex_libraries.clone();
            thread::spawn(move || {
                let result =
                    Plex::sign_in().and_then(|plex| Ok((plex.clone(), plex.albums(&wanted)?)));
                let _ = tx.send(Event::Library(result));
            });
        }
    });
    ui.on_search({
        let state = state.clone();
        move |query| state.borrow_mut().filter(query.as_str())
    });
    ui.on_close_album({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            state.borrow_mut().close_album(&ui);
        }
    });
    ui.on_select_album({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(&index) = state.lookup.get(key.as_str()) else {
                return;
            };
            let album = state.albums[index].clone();
            if let Some(first) = state.loaded_tracks.get(key.as_str()).and_then(|tracks| tracks.first()) {
                warm(&state.plex, first);
            }
            state.tracks.clear();
            ui.set_selected_key(key.clone());
            ui.set_album_title(album.title.as_str().into());
            ui.set_album_year(if album.year > 0 {
                album.year.to_string().into()
            } else {
                "".into()
            });
            ui.set_album_artist(album.parent_title.as_str().into());
            ui.set_selected_art(state.artwork.get(key.as_str()).cloned().unwrap_or_default());
            // Upgrade the sidebar cover to full high resolution from disk cache or Plex.
            if album.local_path.is_none() && !album.thumb.is_empty() {
                let (plex, thumb, tx) = (state.plex.clone(), album.thumb.clone(), tx.clone());
                let (generation, art_key) = (state.cache_generation, album.rating_key.clone());
                thread::spawn(move || {
                    let art = cached_or_plex_cover_at_size(plex.as_ref(), &art_key, &thumb, NOW_ART_SIZE);
                    let _ = tx.send(Event::SelectedArt(generation, art_key, art));
                });
            }
            if let Some(tracks) = state.loaded_tracks.get(key.as_str()).cloned() {
                state.present_tracks(&ui, tracks);
                return;
            }
            ui.set_tracks(ModelRc::default());
            ui.set_tracks_status(if state.plex.is_some() || ui.get_connecting() {
                "Loading…".into()
            } else {
                "Connect to Plex to see these songs.".into()
            });
            state.fetch_tracks(key.as_str(), &tx);
        }
    });
    ui.on_prefetch_album_tracks({
        let (state, tx) = (state.clone(), tx.clone());
        move |key| {
            let mut state = state.borrow_mut();
            if state.tracks_pending.len() < 3 {
                state.fetch_tracks(key.as_str(), &tx);
            }
        }
    });
    ui.on_play_search_hit({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |key, index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            if let Some(tracks) = state.loaded_tracks.get(key.as_str()).cloned() {
                state.play_from(&ui, &tx, tracks, index as usize);
            }
        }
    });
    ui.on_search_hit_action({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |key, index, action, target| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(tracks) = state.loaded_tracks.get(key.as_str()).cloned() else {
                return;
            };
            let index = index as usize;
            let Some(track) = tracks.get(index).cloned() else {
                return;
            };
            if action == 2 {
                // Shuffle the album and start from the chosen song, like the album track menu.
                let mut order: Vec<_> = (0..tracks.len()).collect();
                fastrand::shuffle(&mut order);
                let selected = order
                    .iter()
                    .position(|&row| row == index)
                    .unwrap_or_default();
                let shuffled = order.into_iter().map(|row| tracks[row].clone()).collect();
                state.play_from(&ui, &tx, shuffled, selected);
            } else {
                state.use_tracks(&ui, &tx, vec![track], action, target);
            }
        }
    });
    ui.on_request_visible_art({
        let (state, tx) = (state.clone(), tx.clone());
        move |top, height, row_height, year_height, columns, tile_px, radius_px| {
            let mut state = state.borrow_mut();
            let tile = tile_px.round().max(48.0) as u32;
            TILE_RADIUS_PX.store(radius_px.round().max(0.0) as u32, Ordering::Relaxed);
            let decoded_at = TILE_PX.load(Ordering::Relaxed);
            if tile.abs_diff(decoded_at) * 100 > decoded_at * 12 {
                // Tiles changed size a lot (window resized): redo the covers at the new size.
                TILE_PX.store(tile, Ordering::Relaxed);
                state.artwork.clear();
                state.pending_art.clear();
                for index in 0..state.album_model.row_count() {
                    if let Some(mut row) = state.album_model.row_data(index)
                        && row.art.size().width > 0
                    {
                        row.art = Image::default();
                        state.album_model.set_row_data(index, row);
                    }
                }
            }
            let plex = state.plex.clone();
            let columns = columns.max(1) as usize;
            if columns != state.album_columns {
                state.album_columns = columns;
                state.rebuild_album_rows();
            }
            let row_height = row_height.max(1.0);
            let mut y = 0.0;
            let mut visible = Vec::new();
            for row in state.album_rows.iter() {
                let next = y
                    + row_height
                    + if row.has_year { year_height } else { 0.0 }
                    + if row.heading.is_empty() { 0.0 } else { 27.0 };
                if next >= top && y <= top + height + row_height {
                    visible.extend(row.offset as usize..(row.offset + row.count) as usize);
                }
                if y > top + height + row_height {
                    break;
                }
                y = next;
            }
            let visible: Vec<usize> = visible
                .into_iter()
                .filter_map(|row| state.visible.get(row).copied())
                .collect();
            state.on_screen = visible.iter().map(|&index| state.albums[index].rating_key.clone()).collect();
            for index in visible {
                let album = &state.albums[index];
                let saved = cover_file(&album.rating_key).is_some_and(|f| f.is_file());
                if !saved && state.pending_art.len() >= 6 {
                    continue;
                }
                if state.pending_art.len() >= 18 {
                    break;
                }
                if (album.thumb.is_empty() && album.local_path.is_none())
                    // Cached covers load instantly even before Plex connects.
                    || (album.local_path.is_none() && plex.is_none() && !saved)
                    || state.artwork.contains_key(&album.rating_key)
                    || state.missing_art.contains(&album.rating_key)
                    || state.pending_art.contains(&album.rating_key)
                {
                    continue;
                }
                let (key, thumb, path) = (
                    album.rating_key.clone(),
                    album.thumb.clone(),
                    album.local_path.clone(),
                );
                state.pending_art.insert(key.clone());
                let generation = state.cache_generation;
                let (plex, tx) = (plex.clone(), tx.clone());
                thread::spawn(move || {
                    let art = if let Some(path) = path {
                        local::art(&path).and_then(|data| decode_cover(&data))
                    } else {
                        cached_or_plex_cover(plex.as_ref(), &key, &thumb)
                    };
                    let _ = tx.send(Event::Artwork(generation, key, art));
                });
            }
        }
    });
    ui.on_sort_albums({
        let state = state.clone();
        move |sort| {
            let mut state = state.borrow_mut();
            state.album_sort = sort;
            let query = state.query.clone();
            state.filter(&query);
        }
    });
    ui.on_group_albums({
        let state = state.clone();
        move |group| {
            let mut state = state.borrow_mut();
            state.album_group = group;
            let query = state.query.clone();
            state.filter(&query);
        }
    });
    ui.on_filter_local({
        let state = state.clone();
        move |local| {
            let mut state = state.borrow_mut();
            state.local_only = local;
            let query = state.query.clone();
            state.filter(&query);
        }
    });
    ui.on_start_local({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_local_enabled(!ui.get_local_enabled());
            let mut state = state.borrow_mut();
            if ui.get_local_enabled() {
                state.save(&ui, "Local files enabled");
                state.scan_local(&ui, &tx);
            } else {
                if ui.get_selected_key().as_str().starts_with("local-album:") {
                    state.close_album(&ui);
                }
                state.local_scan += 1;
                state.local_only = false;
                ui.set_source_index(0);
                state.local_albums.clear();
                state
                    .loaded_tracks
                    .retain(|key, _| !key.starts_with("local-album:"));
                state.rebuild_library(&ui);
                ui.set_local_status("".into());
                state.save(&ui, "Local files disabled");
            }
        }
    });
    state.borrow().publish_local_folders(&ui);
    // The library from last time shows straight away, before Plex connects.
    if let Some(albums) = albums_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Vec<Entry>>(&bytes).ok())
        && !albums.is_empty()
    {
        let mut state = state.borrow_mut();
        state.plex_albums = albums;
        state.rebuild_library(&ui);
    }
    if let Some(saved) = lyrics_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<HashMap<String, Vec<lyrics::Line>>>(&bytes).ok())
    {
        state
            .borrow_mut()
            .lyrics_cache
            .extend(saved.into_iter().map(|(key, lines)| (key, Some(lines))));
    }
    // Sonic crashed last time: say so (the details are in crash.log).
    if let Some(log) = library::path().map(|path| path.with_file_name("crash.log")) {
        let size = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let seen = log.with_extension("seen");
        let reported: u64 = std::fs::read_to_string(&seen).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        if size > reported {
            ui.set_playback_error(format!("Sonic ran into a problem last time. Details: {}", log.display()).into());
            let _ = std::fs::write(&seen, size.to_string());
        }
    }
    // Album tracks saved by an earlier run: albums open instantly, nothing reloads.
    if let Some(saved) = tracks_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<HashMap<String, Vec<Entry>>>(&bytes).ok())
    {
        state.borrow_mut().loaded_tracks.extend(saved);
    }
    ui.on_open_local_folder({
        let state = state.clone();
        move || {
            if let Some(folder) = state.borrow().local_roots().into_iter().next() {
                let _ = open::that_detached(folder);
            }
        }
    });
    ui.on_add_local_folder({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |path| {
            let Some(ui) = weak.upgrade() else { return };
            let path = path.trim().trim_matches('"').to_owned();
            if path.is_empty() {
                return;
            }
            state.borrow_mut().add_local_folder(&ui, &tx, PathBuf::from(path));
        }
    });
    ui.on_browse_local_folder({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            #[cfg(windows)]
            let picked = desktop::pick_folder(&ui);
            #[cfg(not(windows))]
            let picked = rfd::FileDialog::new().set_title("Choose a music folder").pick_folder();
            if let Some(path) = picked {
                state.borrow_mut().add_local_folder(&ui, &tx, path);
            }
        }
    });
    ui.on_remove_local_folder({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let mut folders = state.local_roots();
            if let Ok(index) = usize::try_from(index)
                && index < folders.len()
            {
                folders.remove(index);
            }
            // Removing the last folder goes back to the default one.
            state.set_local_folders(&ui, &tx, folders);
        }
    });
    ui.on_refresh_library({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.reload_all_loudness = true;
            if ui.get_local_enabled() {
                state.scan_local(&ui, &tx);
            }
            if !ui.get_connecting()
                && let Some(plex) = state.plex.clone()
            {
                ui.set_connecting(true);
                let tx = tx.clone();
                let wanted = state.data.preferences.plex_libraries.clone();
                thread::spawn(move || {
                    let result = plex.albums(&wanted).map(|albums| (plex, albums));
                    let _ = tx.send(Event::Library(result));
                });
            }
        }
    });
    ui.on_album_action({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |album, action, target| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if let Some(tracks) = state.loaded_tracks.get(album.as_str()).cloned() {
                state.use_tracks(&ui, &tx, tracks, action, target);
            } else if let Some(plex) = state.plex.clone()
                && let Some(index) = state.lookup.get(album.as_str()).copied()
            {
                let album = state.albums[index].clone();
                let generation = state.cache_generation;
                let tx = tx.clone();
                thread::spawn(move || {
                    let result = plex.tracks(&album);
                    let _ = tx.send(Event::AlbumAction(
                        generation,
                        album.rating_key,
                        action,
                        target,
                        result,
                    ));
                });
            }
        }
    });
    ui.on_track_action({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index, action, target| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let index = index as usize;
            let Some(track) = state.tracks.get(index).cloned() else {
                return;
            };
            if action == 2 {
                let mut indices: Vec<_> = (0..state.tracks.len()).collect();
                fastrand::shuffle(&mut indices);
                let selected = indices
                    .iter()
                    .position(|&row| row == index)
                    .unwrap_or_default();
                let tracks = indices
                    .into_iter()
                    .map(|row| state.tracks[row].clone())
                    .collect();
                state.play_from(&ui, &tx, tracks, selected);
                return;
            }
            let tracks = vec![track];
            state.use_tracks(&ui, &tx, tracks, action, target);
        }
    });
    ui.on_queue_track_action({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index, action, target| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let index = index as usize;
            let Some(track) = state.queue.get(index).cloned() else {
                return;
            };
            if action == 2 {
                let grouped = ui
                    .get_queue_lines()
                    .iter()
                    .any(|row| row.index == index as i32 && row.grouped);
                let mut start = index;
                let mut end = index + 1;
                if grouped {
                    let key = track_art_key(&track);
                    while start > state.current && track_art_key(&state.queue[start - 1]) == key {
                        start -= 1;
                    }
                    while end < state.queue.len() && track_art_key(&state.queue[end]) == key {
                        end += 1;
                    }
                }
                let mut rows: Vec<_> = (start..end).collect();
                fastrand::shuffle(&mut rows);
                let selected = rows
                    .iter()
                    .position(|&row| row == index)
                    .unwrap_or_default();
                let tracks = rows
                    .into_iter()
                    .map(|row| state.queue[row].clone())
                    .collect();
                state.splice_play(&ui, &tx, tracks, selected);
            } else {
                state.use_tracks(&ui, &tx, vec![track], action, target);
            }
        }
    });
    ui.on_prefetch_library_track({
        let (state, tx) = (state.clone(), tx.clone());
        move |album, index| {
            let mut state = state.borrow_mut();
            if !state.queue.is_empty() {
                return;
            }
            let tracks = if album.is_empty() {
                Some(&state.tracks)
            } else {
                state.loaded_tracks.get(album.as_str())
            };
            if let Some(track) = tracks
                .and_then(|tracks| tracks.get(index as usize))
                .cloned()
            {
                state.prefetch_track(&tx, track);
            }
        }
    });
    ui.on_select_track({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.queue_album(&ui, &tx, index as usize);
        }
    });
    ui.on_toggle_play({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if let Some(player) = &state.player
                && !player.sink.empty()
            {
                if player.sink.is_paused() {
                    player.sink.play();
                } else {
                    player.sink.pause();
                }
                ui.set_playing(!player.sink.is_paused());
            } else if !state.loading {
                if state.queue.is_empty() {
                    state.queue_album(&ui, &tx, 0);
                } else {
                    // After the queue ended, Play goes on to songs added since
                    // (instead of replaying the last one).
                    let index = if state.queue_ended && state.current + 1 < state.queue.len() {
                        state.current + 1
                    } else {
                        state.current
                    };
                    state.start(&ui, &tx, index);
                }
            }
        }
    });
    ui.on_next_track({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            if let Some(ui) = weak.upgrade() {
                state.borrow_mut().advance(&ui, &tx, false);
            }
        }
    });
    ui.on_previous_track({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut state = state.borrow_mut();
            // Past halfway: start this song over.
            if ui.get_duration() > 0.0
                && ui.get_position() >= ui.get_duration() / 2.0
                && state
                    .player
                    .as_ref()
                    .is_some_and(|player| !player.sink.empty())
            {
                drop(state);
                ui.invoke_seek(0.0);
                return;
            }
            // Otherwise the song before it in the queue, or from before this queue.
            if state.current > 0 {
                let index = state.current - 1;
                state.start(&ui, &tx, index);
            } else if !state.previous_from_history(&ui, &tx) && !state.queue.is_empty() {
                state.jam_dirty = true;
                state.start(&ui, &tx, 0);
            }
        }
    });
    ui.on_seek({
        let (state, tx) = (state.clone(), tx.clone());
        move |seconds| {
            if let Ok(position) = Duration::try_from_secs_f32(seconds.max(0.0)) {
                let mut state = state.borrow_mut();
                // Your own seek: share it with the jam.
                state.jam_dirty = true;
                state.seek(&tx, position);
            }
        }
    });
    ui.on_select_queue({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            if let Some(ui) = weak.upgrade() {
                state.borrow_mut().start(&ui, &tx, index as usize);
            }
        }
    });
    ui.on_queue_drop_index({
        let weak = ui.as_weak();
        move |index, distance| {
            weak.upgrade()
                .map(|ui| queue_drop_index(ui.get_queue_lines().iter(), index, distance))
                .unwrap_or(index)
        }
    });
    ui.on_move_queue({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |row, delta| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let from = row as usize;
            let to = row.saturating_add(delta) as usize;
            if from == to || from >= state.queue.len() || to >= state.queue.len() {
                return;
            }
            let entry = state.queue.remove(from);
            state.queue.insert(to, entry);
            state.queue_edited = true;
            state.original_order.clear();
            match queue_after_move(state.current, from, to) {
                QueueMove::Follow(current) => state.current = current,
                // A song dropped onto the playing spot plays now.
                QueueMove::PlayNow(index) => state.start(&ui, &tx, index),
            }
            state.publish_queue(&ui);
        }
    });
    ui.on_remove_queue({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |row| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let row = row as usize;
            if row >= state.queue.len() {
                return;
            }
            if row == state.current {
                state.scrobble(&tx);
            }
            state.queue.remove(row);
            state.queue_edited = true;
            state.original_order.clear();
            if state.queue.is_empty() {
                state.stop_and_clear(&ui);
            } else {
                if row == state.current {
                    if row < state.queue.len() {
                        // The next song takes its place (paused if it was paused).
                        state.pause_after_start = !state.jam_playing(&ui);
                        state.start(&ui, &tx, row);
                    } else if state.repeat_mode == 1 {
                        state.start(&ui, &tx, 0);
                    } else {
                        // It was the last song: stop at the end of the queue.
                        state.stop_playback(&ui);
                        state.current = row - 1;
                        state.queue_ended = true;
                        ui.set_notice("End of queue".into());
                    }
                } else if row < state.current {
                    state.current -= 1;
                }
                state.publish_queue(&ui);
            }
        }
    });
    ui.on_clear_queue({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if state.queue.get(state.current).is_some() {
                    state.clear_up_next(&ui);
                } else {
                    state.scrobble(&tx);
                    state.stop_and_clear(&ui);
                }
            }
        }
    });
    ui.on_shuffle({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.shuffled = !state.shuffled;
            let mut order: Vec<_> = (0..state.queue.len()).collect();
            if state.shuffled {
                state.original_order = state
                    .queue
                    .iter()
                    .map(|track| track.rating_key.clone())
                    .collect();
                // Only what's still to come: the playing song stays put, and songs
                // already played don't get mixed back in (or push upcoming ones
                // behind the playing song, where they'd never play).
                let upcoming = (state.current + 1).min(order.len());
                fastrand::shuffle(&mut order[upcoming..]);
            } else if !state.original_order.is_empty() {
                let mut positions = HashMap::<&str, std::collections::VecDeque<usize>>::new();
                for (index, key) in state.original_order.iter().enumerate() {
                    positions.entry(key.as_str()).or_default().push_back(index);
                }
                order.sort_by_cached_key(|&row| {
                    positions
                        .get_mut(state.queue[row].rating_key.as_str())
                        .and_then(|slots| slots.pop_front())
                        .unwrap_or(usize::MAX)
                });
            }
            if let Some(index) = order.iter().position(|&row| row == state.current) {
                state.current = index;
            }
            state.queue = order
                .into_iter()
                .map(|row| state.queue[row].clone())
                .collect();
            ui.set_shuffled(state.shuffled);
            state.publish_queue(&ui);
        }
    });
    ui.on_repeat({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.repeat_mode = (state.repeat_mode + 1) % 3;
            ui.set_repeat_mode(state.repeat_mode);
            state.sync_handoff(&ui, &tx);
        }
    });
    ui.on_mute({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if !state.muted && state.volume == 0.0 {
                    state.volume = 0.8;
                } else {
                    state.muted = !state.muted;
                }
                state.apply_volume(&ui);
            }
        }
    });
    ui.on_volume({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |volume| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.volume = volume.clamp(0.0, 1.0);
            state.muted = false;
            state.apply_volume(&ui);
        }
    });
    ui.on_playlist_selected({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |row| {
            if let Some(ui) = weak.upgrade() {
                state.borrow().select_playlist(&ui, row);
            }
        }
    });
    ui.on_create_playlist({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |name| {
            let Some(ui) = weak.upgrade() else { return };
            let name = name.trim();
            if name.is_empty() {
                ui.set_playlist_target(-1);
                return;
            }
            let mut state = state.borrow_mut();
            let index = state.data.playlists.len() as i32;
            state.data.playlists.push(Playlist {
                name: name.to_owned(),
                ..Playlist::default()
            });
            ui.set_playlist_target(index);
            ui.set_creating_playlist(false);
            state.publish_playlists(&ui);
            state.save(&ui, "Playlist created");
        }
    });
    ui.on_rename_playlist({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |name| {
            let Some(ui) = weak.upgrade() else { return };
            if name.trim().is_empty() {
                return;
            }
            let mut state = state.borrow_mut();
            if let Some(playlist) = state
                .data
                .playlists
                .get_mut(ui.get_playlist_current() as usize)
            {
                playlist.name = name.trim().to_owned();
                state.publish_playlists(&ui);
                state.save(&ui, "Playlist renamed");
            }
        }
    });
    ui.on_delete_playlist_at({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            if index >= state.data.playlists.len() {
                return;
            }
            state.data.playlists.remove(index);
            let current = ui.get_playlist_current();
            ui.set_playlist_current(match current {
                c if c == index as i32 => -1,
                c if c > index as i32 => c - 1,
                c => c,
            });
            if ui.get_playlist_target() >= index as i32 {
                ui.set_playlist_target(ui.get_playlist_target() - 1);
            }
            state.publish_playlists(&ui);
            state.save(&ui, "Playlist deleted");
        }
    });
    ui.on_add_to_playlist({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |list, track| {
            if let Some(ui) = weak.upgrade() {
                state
                    .borrow_mut()
                    .add_to_playlist(&ui, list as usize, track);
            }
        }
    });
    ui.on_choose_playlist_cover({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(path) = rfd::FileDialog::new()
                .add_filter("Image", &["png", "jpg", "jpeg", "webp"])
                .pick_file()
            else {
                return;
            };
            let mut data = Vec::new();
            let pixels = File::open(path)
                .and_then(|file| file.take(32 * 1024 * 1024).read_to_end(&mut data))
                .ok()
                .and_then(|_| decode_cover(&data));
            let Some(pixels) = pixels else {
                ui.set_notice("Couldn't read that picture.".into());
                return;
            };
            let mut encoded = Vec::new();
            use image::ImageEncoder;
            if image::codecs::png::PngEncoder::new(&mut encoded)
                .write_image(
                    pixels.as_bytes(),
                    pixels.width(),
                    pixels.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .is_err()
            {
                return;
            }
            let mut state = state.borrow_mut();
            if let Some(playlist) = state
                .data
                .playlists
                .get_mut(ui.get_playlist_current() as usize)
            {
                playlist.cover = encoded;
                state.publish_playlists(&ui);
                state.save(&ui, "Playlist cover saved");
            }
        }
    });
    ui.on_playlist_queue_action({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index, shuffle| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(playlist) = state.data.playlists.get(index as usize) else {
                return;
            };
            if let Some(id) = &playlist.server_id
                && !state
                    .plex
                    .as_ref()
                    .is_some_and(|plex| plex.server_id == *id)
            {
                ui.set_playback_error("Connect to this playlist's Plex server first.".into());
                return;
            }
            let mut entries = playlist.items.clone();
            if shuffle {
                fastrand::shuffle(&mut entries);
                state.load_queue(&ui, &tx, entries, 0);
            } else {
                state.use_tracks(&ui, &tx, entries, 1, 0);
            }
        }
    });
    ui.on_play_playlist({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |row| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(playlist) = state.data.playlists.get(ui.get_playlist_current() as usize)
            else {
                return;
            };
            if let Some(id) = &playlist.server_id
                && !state
                    .plex
                    .as_ref()
                    .is_some_and(|plex| plex.server_id == *id)
            {
                ui.set_notice("Connect to this playlist's Plex server first.".into());
                return;
            }
            let entries = playlist.items.clone();
            state.load_queue(&ui, &tx, entries, row as usize);
        }
    });
    ui.on_remove_playlist_track({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |row| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let index = ui.get_playlist_current();
            if let Some(playlist) = state.data.playlists.get_mut(index as usize)
                && (row as usize) < playlist.items.len()
            {
                playlist.items.remove(row as usize);
                state.select_playlist(&ui, index);
                state.save(&ui, "Removed from playlist");
            }
        }
    });
    ui.on_move_playlist_track({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |row, delta| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let index = ui.get_playlist_current();
            let (from, to) = (row as usize, row.saturating_add(delta) as usize);
            if let Some(playlist) = state.data.playlists.get_mut(index as usize)
                && from < playlist.items.len()
                && to < playlist.items.len()
            {
                let item = playlist.items.remove(from);
                playlist.items.insert(to, item);
                state.select_playlist(&ui, index);
                state.save(&ui, "Playlist order saved");
            }
        }
    });
    ui.on_save_theme({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |input| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some([r, g, b]) = parse_theme(input.as_str()) {
                ui.set_theme_value(format!("#{r:02x}{g:02x}{b:02x}").into());
                let mut state = state.borrow_mut();
                state.refresh_theme(&ui);
                state.save(&ui, "Theme saved");
            } else {
                ui.set_notice("Enter a color such as #204070.".into());
            }
        }
    });
    ui.on_pick_theme_color({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            #[cfg(windows)]
            {
                let seed = parse_theme(ui.get_theme_value().as_str()).unwrap_or([15, 23, 42]);
                if let Some([r, g, b]) = desktop::pick_color(&ui, seed) {
                    ui.invoke_save_theme(format!("#{r:02x}{g:02x}{b:02x}").into());
                }
            }
            #[cfg(not(windows))]
            let _ = ui;
        }
    });
    ui.on_refresh_theme({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            if let Some(ui) = weak.upgrade() {
                state.borrow().refresh_theme(&ui);
            }
        }
    });
    ui.on_refresh_connection({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_connecting() {
                return;
            }
            let Some(plex) = state.borrow().plex.clone() else {
                return;
            };
            ui.set_connecting(true);
            ui.set_refreshing_connection(true);
            ui.set_connection_status("".into());
            let tx = tx.clone();
            thread::spawn(move || {
                let _ = tx.send(Event::PlexConnection(plex.refresh_connection()));
            });
        }
    });
    ui.on_reset_art({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            clear_cover_cache();
            state.borrow_mut().invalidate_library_cache(&ui, &tx);
            ui.set_cache_status("Cache cleared.".into());
            ui.invoke_refresh_library();
        }
    });
    ui.on_slsk_search({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |query, kind| {
            let Some(ui) = weak.upgrade() else { return };
            let query = query.trim().to_owned();
            if query.is_empty() {
                return;
            }
            let mut state = state.borrow_mut();
            let Some(plex) = state.plex.clone() else {
                ui.set_slsk_status("Sign in to Plex first.".into());
                return;
            };
            let candidates = state.hub_candidates();
            if candidates.is_empty() {
                ui.set_slsk_status("Set your jam server address in Settings → Tracking first.".into());
                return;
            }
            state.slsk_gen += 1;
            let generation = state.slsk_gen;
            let kind_str = match kind {
                1 => "album",
                2 => "track",
                _ => "all",
            };
            ui.set_slsk_kind(kind);
            ui.set_slsk_searching(true);
            ui.set_slsk_status("Searching Soulseek and looking up covers…".into());
            let token = plex.account_token();
            let tx = tx.clone();
            thread::spawn(move || {
                let result = hub::search(&candidates, &token, &query, kind_str);
                let _ = tx.send(Event::SlskSearch(generation, result));
            });
        }
    });
    ui.on_slsk_download({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let index = index as usize;
            let Some(item) = state.slsk_items.get(index).cloned() else { return };
            let Some(plex) = state.plex.clone() else {
                ui.set_notice("Sign in to Plex first.".into());
                return;
            };
            if let Some(mut row) = state.slsk_model.row_data(index) {
                row.state = "busy".into();
                state.slsk_model.set_row_data(index, row);
            }
            let candidates = state.hub_candidates();
            let token = plex.account_token();
            let (tx, generation) = (tx.clone(), state.slsk_gen);
            thread::spawn(move || {
                let result = hub::download(&candidates, &token, &item);
                let _ = tx.send(Event::SlskDownloadDone(generation, index, result));
            });
        }
    });
    ui.on_slsk_job({
        let (state, tx) = (state.clone(), tx.clone());
        move |id, action| {
            let state = state.borrow();
            let Some(plex) = state.plex.clone() else { return };
            let (candidates, token, tx) = (state.hub_candidates(), plex.account_token(), tx.clone());
            thread::spawn(move || {
                let _ = tx.send(Event::SlskJob(hub::job_action(&candidates, &token, &id, &action)));
            });
        }
    });
    ui.on_slsk_refresh_downloads({
        let (state, tx) = (state.clone(), tx.clone());
        move || {
            state.borrow_mut().poll_slsk_downloads(&tx);
        }
    });
    ui.on_ask_delete({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |kind, key, index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if kind == 0 {
                let Some(&row) = state.lookup.get(key.as_str()) else { return };
                let album = &state.albums[row];
                if album.local_path.is_some() {
                    ui.set_playback_error("Local files can't be deleted here.".into());
                    return;
                }
                let title = album.title.clone();
                state.pending_delete = Some((album.rating_key.clone(), None, title.clone()));
                ui.set_delete_title(title.into());
                ui.set_delete_detail("This permanently removes the album and its files from Plex.".into());
                ui.set_delete_open(true);
            } else {
                let track = if kind == 4 {
                    state.loaded_tracks.get(key.as_str()).and_then(|t| t.get(index as usize)).cloned()
                } else {
                    state.tracks.get(index as usize).cloned()
                };
                let Some(track) = track else { return };
                if track.local_path.is_some() {
                    ui.set_playback_error("Local files can't be deleted here.".into());
                    return;
                }
                let album_key = if key.is_empty() { track.parent_rating_key.clone() } else { key.to_string() };
                let title = track.title.clone();
                state.pending_delete = Some((album_key, Some(track.rating_key.clone()), title.clone()));
                ui.set_delete_title(title.into());
                ui.set_delete_detail("This permanently removes the song and its file from Plex.".into());
                ui.set_delete_open(true);
            }
        }
    });
    ui.on_confirm_delete({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some((album_key, track_key, _)) = state.pending_delete.take() else { return };
            let Some(plex) = state.plex.clone() else {
                ui.set_playback_error("Sign in to Plex first.".into());
                return;
            };
            let target = track_key.clone().unwrap_or_else(|| album_key.clone());
            let tx = tx.clone();
            thread::spawn(move || {
                let result = plex.delete_item(&target);
                let _ = tx.send(Event::Deleted(album_key, track_key, result));
            });
        }
    });
    ui.on_open_cover_picker({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(&row) = state.lookup.get(key.as_str()) else { return };
            let album = state.albums[row].clone();
            if album.local_path.is_some() {
                ui.set_playback_error("Cover replacement is for Plex albums.".into());
                return;
            }
            let token = state.plex.as_ref().map(Plex::account_token).unwrap_or_default();
            let candidates = state.hub_candidates();
            state.cover_picker_gen += 1;
            let generation = state.cover_picker_gen;
            state.cover_picker_album = album.rating_key.clone();
            state.cover_choices.clear();
            state.cover_model.set_vec(Vec::new());
            ui.set_cover_picker_title(album.title.as_str().into());
            ui.set_cover_picker_status("".into());
            ui.set_cover_picker_loading(true);
            ui.set_cover_picker_open(true);
            let tx = tx.clone();
            thread::spawn(move || {
                let result = hub::search_covers(&candidates, &token, &album.parent_title, &album.title);
                let _ = tx.send(Event::CoversFound(generation, result));
            });
        }
    });
    ui.on_pick_cover({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let Some(choice) = state.cover_choices.get(index as usize).cloned() else { return };
            let Some(plex) = state.plex.clone() else {
                ui.set_cover_picker_status("Sign in to Plex first.".into());
                return;
            };
            let album_key = state.cover_picker_album.clone();
            ui.set_cover_picker_status("Uploading cover to Plex…".into());
            let tx = tx.clone();
            thread::spawn(move || {
                let result = plex.set_poster(&album_key, &choice.url);
                let _ = tx.send(Event::CoverApplied(album_key, result));
            });
        }
    });
    ui.on_sign_out({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_connecting() {
                return;
            }
            let mut state = state.borrow_mut();
            // Leave the jam first, so clearing the queue here doesn't clear it
            // for everyone (and a different account gets its own jam).
            state.end_jam(&ui);
            state.scrobble(&tx);
            state.stop_and_clear(&ui);
            let forget = Plex::forget();
            state.plex = None;
            state.cache_generation += 1;
            ui.set_connection_status("".into());
            state.plex_albums.clear();
            state.tracks_pending.clear();
            state
                .loaded_tracks
                .retain(|key, _| key.starts_with("local-album:"));
            state.albums.clear();
            state.lookup.clear();
            state.artwork.clear();
            state.pending_art.clear();
            state.missing_art.clear();
            state.query.clear();
            state.rebuild_library(&ui);
            ui.set_connected(false);
            ui.set_search_text("".into());
            state.close_album(&ui);
            ui.set_status(match forget {
                Ok(()) => "Connect Plex to browse your music.".into(),
                Err(err) => format!(
                    "Signed out for this session. Couldn't remove the saved Plex login: {err}"
                )
                .into(),
            });
        }
    });
    ui.on_toggle_plex_library({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut state = state.borrow_mut();
                let Some(plex) = state.plex.clone() else {
                    return;
                };
                let Some((key, _)) = plex.sections.get(index as usize).cloned() else {
                    return;
                };
                let mut chosen = plex.chosen_sections(&state.data.preferences.plex_libraries);
                if let Some(at) = chosen.iter().position(|k| *k == key) {
                    if chosen.len() == 1 {
                        ui.set_notice("Keep at least one music library selected.".into());
                        return;
                    }
                    chosen.remove(at);
                } else {
                    chosen.push(key);
                }
                // Everything selected is saved as "all", so libraries added later show up too.
                state.data.preferences.plex_libraries = if chosen.len() == plex.sections.len() {
                    Vec::new()
                } else {
                    chosen
                };
                state.publish_plex_libraries(&ui);
                state.save(&ui, "Music libraries saved");
            }
            // Reload albums from the new selection.
            ui.invoke_refresh_library();
        }
    });
    ui.on_lyrics_layout({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |chars| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut state) = state.try_borrow_mut() else {
                return;
            };
            let chars = chars.max(8) as usize;
            if chars != state.lyrics_chars {
                state.lyrics_chars = chars;
                state.present_lyrics(&ui);
            }
        }
    });
    ui.on_toggle_online_lyrics({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_online_lyrics(!ui.get_online_lyrics());
            let mut state = state.borrow_mut();
            // Let tracks without lyrics be looked up again with the new setting.
            state.lyrics_cache.retain(|_, lines| lines.is_some());
            state.lyrics_failed.clear();
            state.lyrics_key.clear();
            state.save(&ui, "Lyrics setting saved");
        }
    });
    ui.on_toggle_normalizer({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_normalizer_enabled(!ui.get_normalizer_enabled());
            state
                .borrow()
                .equalizer
                .set_normalizer(ui.get_normalizer_enabled());
        }
    });
    ui.on_eq_band({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |index, gain| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if let Some(band) = state.eq_gains.get_mut(index as usize) {
                *band = gain.clamp(-12.0, 12.0);
                ui.get_eq_gains().set_row_data(index as usize, *band);
                ui.set_eq_preset_index(6);
                state.update_eq_curve(&ui);
                state.equalizer.update(&state.eq_gains, state.eq_preamp);
            }
        }
    });
    ui.on_eq_level({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |gain| {
            let mut state = state.borrow_mut();
            state.eq_preamp = gain.clamp(-12.0, 12.0);
            if let Some(ui) = weak.upgrade() {
                ui.set_eq_preamp(state.eq_preamp);
            }
            state.equalizer.set_preamp(state.eq_preamp);
        }
    });
    ui.on_eq_preset({
        let (state, weak) = (state.clone(), ui.as_weak());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(preset) = eq::PRESETS.get(index as usize) else {
                return;
            };
            state.eq_gains = *preset;
            state.publish_eq(&ui);
        }
    });
    ui.on_connect_lastfm({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |key, secret| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if state.fm_busy || state.fm_session.is_some() {
                return;
            }
            if key.trim().is_empty() || secret.trim().is_empty() {
                ui.set_lastfm_status("Enter your Last.fm API key and secret.".into());
                return;
            }
            state.fm_busy = true;
            state.fm_generation += 1;
            let generation = state.fm_generation;
            state.fm_pending = None;
            ui.set_lastfm_pending(false);
            ui.set_lastfm_status("Opening Last.fm sign-in…".into());
            let tx = tx.clone();
            let (key, secret) = (key.to_string(), secret.to_string());
            thread::spawn(move || {
                let _ = tx.send(Event::FmPending(
                    generation,
                    lastfm::ClientKeys::authorize(key, secret),
                ));
            });
        }
    });
    ui.on_approve_lastfm({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(pending) = state.fm_pending.clone() else {
                return;
            };
            if state.fm_busy {
                return;
            }
            state.fm_busy = true;
            let generation = state.fm_generation;
            let tx = tx.clone();
            ui.set_lastfm_status("Checking Last.fm approval…".into());
            thread::spawn(move || {
                let _ = tx.send(Event::FmConnected(generation, pending.finish()));
            });
        }
    });
    ui.on_disconnect_lastfm({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            state.fm_generation += 1;
            let forget = lastfm::Session::forget();
            state.fm_session = None;
            state.fm_pending = None;
            state.fm_busy = false;
            ui.set_lastfm_connected(false);
            ui.set_lastfm_pending(false);
            ui.set_lastfm_status(match forget {
                Ok(()) => "Not connected".into(),
                Err(error) => format!(
                    "Not connected for this session. Couldn't clear the saved login: {error}"
                )
                .into(),
            });
        }
    });
    ui.on_test_lastfm({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let state = state.borrow();
            let Some(session) = state.fm_session.clone() else {
                return;
            };
            ui.set_lastfm_status("Testing connection…".into());
            let (tx, generation) = (tx.clone(), state.fm_generation);
            thread::spawn(move || {
                let _ = tx.send(Event::FmTest(generation, session.test()));
            });
        }
    });
    {
        let tx = tx.clone();
        watch_audio_devices(tx.clone());
        thread::spawn(move || match lastfm::Session::restore() {
            Ok(Some(session)) => {
                let _ = tx.send(Event::FmConnected(0, Ok(session)));
            }
            Ok(None) => {}
            Err(error) => {
                let _ = tx.send(Event::FmError(0, error.to_string()));
            }
        });
    }
    if preferences.local_enabled {
        state.borrow_mut().scan_local(&ui, &tx);
    }
    let (discord, discord_messages) = discord::start();
    ui.on_discord_test({
        let (weak, discord) = (ui.as_weak(), discord.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_discord_id().trim().to_owned();
            if id.is_empty() {
                ui.set_discord_status("Enter your Application ID first.".into());
                return;
            }
            ui.set_discord_status("Connecting…".into());
            let _ = discord.send(discord::Update {
                id,
                image: ui.get_discord_image().trim().to_owned(),
                presence: None,
                test: true,
            });
        }
    });
    let mut last_presence = (String::new(), String::new(), 0, false);
    let _ = plex::set_manual_address(&preferences.plex_address);
    ui.on_jam_toggle({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut state) = state.try_borrow_mut() else { return };
            let Some(jam) = state.jam.clone() else {
                ui.set_jam_status("Sign in to Plex first.".into());
                return;
            };
            if jam.joined() {
                jam.leave();
                ui.set_jam_joined(false);
                state.jam_join_pending = false;
                state.jam_failed = None;
                ui.set_jam_status("".into());
                return;
            }
            jam.join();
            ui.set_jam_joined(true);
            // Join what's playing in the jam, or start it with your queue. Before
            // the first look at the jam, wait for it rather than overwrite it.
            match state.jam_snapshot.clone() {
                Some((snapshot, received)) if jam_is_going(&snapshot) => {
                    state.apply_jam(&ui, &tx, &snapshot, received, true);
                }
                Some(_) => state.push_jam(&ui),
                None => {
                    state.jam_join_pending = true;
                    ui.set_jam_status("Joining…".into());
                }
            }
        }
    });
    ui.on_jam_pick_avatar({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            #[cfg(windows)]
            let picked = desktop::pick_image(&ui);
            #[cfg(not(windows))]
            let picked = rfd::FileDialog::new()
                .add_filter("Image", &["png", "jpg", "jpeg", "webp"])
                .pick_file();
            let Some(avatar) = picked
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| jam::avatar_from_image(&bytes))
            else {
                return;
            };
            let Ok(mut state) = state.try_borrow_mut() else { return };
            ui.set_jam_avatar(avatar_image(&avatar));
            state.data.preferences.jam_avatar = avatar.clone();
            state.save(&ui, "Saved your jam picture.");
            if let Some(jam) = &state.jam {
                jam.set_me(jam_name(ui.get_jam_name().as_str()), avatar);
            }
        }
    });
    ui.on_jam_save_settings({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut state) = state.try_borrow_mut() else { return };
            let server_changed = state.data.preferences.jam_server != ui.get_jam_server().trim();
            state.save(&ui, "Saved your listen together settings.");
            if server_changed {
                // Reconnect through the new address, forgetting the old jam.
                state.end_jam(&ui);
                if let Some(plex) = state.plex.clone() {
                    state.start_jam(&plex, &tx);
                }
            } else if let Some(jam) = &state.jam {
                let avatar = state.data.preferences.jam_avatar.clone();
                jam.set_me(jam_name(ui.get_jam_name().as_str()), avatar);
            }
        }
    });
    ui.on_close_to_tray_toggled({
        let (state, weak) = (state.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            #[cfg(windows)]
            desktop::set_close_to_tray(ui.get_close_to_tray());
            if let Ok(mut state) = state.try_borrow_mut() {
                state.save(&ui, "Saved window settings.");
            }
        }
    });
    ui.on_choose_audio_device({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut state) = state.try_borrow_mut() else { return };
            let name = usize::try_from(index - 1)
                .ok()
                .and_then(|i| state.audio_devices.get(i).cloned())
                .unwrap_or_default();
            state.data.preferences.audio_device = name;
            state.save(&ui, "Saved the output device.");
            state.follow_output(&ui, &tx);
        }
    });
    ui.on_apply_plex_address({
        let (state, weak, tx) = (state.clone(), ui.as_weak(), tx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Err(error) = plex::set_manual_address(&ui.get_plex_address()) {
                ui.set_connection_status(error.to_string().into());
                return;
            }
            let Ok(mut state) = state.try_borrow_mut() else { return };
            state.save(&ui, "Saved the Plex address.");
            if ui.get_connecting() {
                return;
            }
            ui.set_connecting(true);
            ui.set_connection_status("Connecting…".into());
            let (tx, plex) = (tx.clone(), state.plex.clone());
            let wanted = state.data.preferences.plex_libraries.clone();
            thread::spawn(move || {
                let event = match plex {
                    Some(plex) => Event::PlexConnection(plex.refresh_connection()),
                    None => match Plex::restore() {
                        Ok(Some(plex)) => Event::Library(plex.albums(&wanted).map(|albums| (plex, albums))),
                        Ok(None) => Event::NoSavedPlex,
                        Err(error) => Event::Library(Err(error)),
                    },
                };
                let _ = tx.send(event);
            });
        }
    });
    ui.set_connecting(true);
    {
        let tx = tx.clone();
        let wanted = preferences.plex_libraries.clone();
        thread::spawn(move || {
            let event = match Plex::restore() {
                Ok(Some(plex)) => {
                    // Unchanged since last time: use the saved album list.
                    let stamp = plex.library_stamp(&wanted);
                    let stamp_path = library::path().map(|path| path.with_file_name("library-stamp"));
                    let saved = stamp_path.as_ref().and_then(|path| std::fs::read_to_string(path).ok());
                    let cached = albums_path()
                        .and_then(|path| std::fs::read(path).ok())
                        .and_then(|bytes| serde_json::from_slice::<Vec<Entry>>(&bytes).ok());
                    match (stamp, cached) {
                        (Some(stamp), Some(albums)) if saved.as_deref() == Some(stamp.as_str()) => {
                            Event::Library(Ok((plex, albums)))
                        }
                        (stamp, _) => {
                            let result = plex.albums(&wanted);
                            if let (Ok(_), Some(stamp), Some(path)) = (&result, stamp, stamp_path) {
                                let _ = cache::write_atomic(&path, stamp.as_bytes());
                            }
                            Event::Library(result.map(|albums| (plex, albums)))
                        }
                    }
                }
                Ok(None) => Event::NoSavedPlex,
                Err(error) => Event::Library(Err(error)),
            };
            let _ = tx.send(event);
        });
    }
    // Visualizer: each band is scaled against its own recent peak so quiet and loud
    // tracks both move the bars; bars rise immediately and fall back smoothly.
    let viz_timer = Timer::default();
    {
        const FLOORS: [f32; 4] = [0.02, 0.012, 0.006, 0.003];
        let levels = Rc::new(VecModel::from(vec![0.0f32; 4]));
        ui.set_viz_levels(ModelRc::from(levels.clone()));
        let (state, weak) = (state.clone(), ui.as_weak());
        let mut peaks = FLOORS;
        let mut shown = [0.0f32; 4];
        viz_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(ui) = weak.upgrade() else { return };
            // Nothing to animate while paused or while the window is in the tray/minimized.
            if !ui.get_playing() || !window_on_screen(&ui) {
                return;
            }
            let Ok(state) = state.try_borrow() else {
                return;
            };
            let raw = state.equalizer.levels();
            for band in 0..4 {
                peaks[band] = (peaks[band] * 0.996).max(raw[band]).max(FLOORS[band]);
                let target = (raw[band] / peaks[band]).sqrt().clamp(0.0, 1.0);
                shown[band] = if target > shown[band] {
                    target
                } else {
                    shown[band] * 0.55 + target * 0.45
                };
                levels.set_row_data(band, shown[band]);
            }
        });
    }
    let exit_state = state.clone();
    let startup_tx = tx.clone();
    let timer = Timer::default();
    let mut media = media::Media::default();
    let weak = ui.as_weak();
    if let Some(place) = preferences.window {
        restore_window(&ui, place);
    }
    let mut maximize = preferences.window.is_some_and(|place| place.maximized);
    #[cfg(windows)]
    ui.show()?;
    // The native window only exists once the event loop runs, so the tray (which also
    // provides close-to-tray and restoring the window from a second launch) and the
    // window icons are set up on the first timer tick that has a window handle.
    #[cfg(windows)]
    let mut tray: Option<desktop::Tray> = None;
    #[cfg(windows)]
    let mut window_icons_set = false;
    let mut notice_shown: (slint::SharedString, Instant) = (Default::default(), Instant::now());
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let Some(ui) = weak.upgrade() else { return };
        // Notices go away on their own: 3 s, or a little longer for long ones.
        let notice = ui.get_notice();
        if notice != notice_shown.0 {
            notice_shown = (notice.clone(), Instant::now());
        } else if !notice.is_empty()
            && notice_shown.1.elapsed() > Duration::from_millis(2500 + 40 * notice.chars().count() as u64)
        {
            ui.set_notice("".into());
            notice_shown.0 = Default::default();
        }
        #[cfg(windows)]
        {
            if tray.is_none() {
                tray = desktop::Tray::attach(&ui);
            }
            if let Some(tray) = &tray {
                instance.activate_if_requested(tray);
            }
            if !window_icons_set {
                window_icons_set = desktop::set_window_icons(&ui);
            }
        }
        let mut state = state.borrow_mut();
        if let Some(place) = window_place(&ui, state.window) {
            if maximize {
                maximize = false;
                #[cfg(windows)]
                desktop::maximize(&ui);
                #[cfg(not(windows))]
                ui.window().set_maximized(true);
            } else {
                state.window = Some(place);
            }
        }
        let now = Instant::now();
        if now.duration_since(state.last_save) >= Duration::from_secs(2) {
            state.last_save = now;
            if let Err(error) = state.flush_session(&ui, false) {
                ui.set_notice(format!("Couldn't save where you are: {error}").into());
            }
        }
        let delta = now - state.last_tick;
        state.last_tick = now;
        if state.was_playing && ui.get_playing() {
            state.listened += delta.min(Duration::from_millis(600));
        }
        state.was_playing = ui.get_playing();
        #[cfg(windows)]
        taskbar::show(ui.get_playing(), !state.queue.is_empty());
        state.sync_handoff(&ui, &tx);
        for event in rx.try_iter().take(12) {
            state.receive(&ui, &tx, event);
        }
        if let Some(player) = &state.player {
            if player.sink.empty() {
                state.cancel_handoff();
                if ui.get_playing() {
                    ui.set_playing(false);
                    state.scrobble(&tx);
                    if let Some(error) = state
                        .player
                        .as_ref()
                        .and_then(|player| player.download.as_ref())
                        .and_then(stream::DownloadStatus::error)
                    {
                        ui.set_playback_error(format!("Plex playback: {error}").into());
                    } else {
                        state.advance(&ui, &tx, true);
                    }
                }
            } else {
                let seconds = player.sink.get_pos().as_secs_f32();
                ui.set_position(seconds);
                ui.set_elapsed(clock(seconds as u64).into());
            }
        }
        state.sync_lyrics(&ui, &tx);
        if ui.get_leveling_note().as_str() != state.leveling_note {
            ui.set_leveling_note(state.leveling_note.as_str().into());
        }
        if ui.get_page() != state.last_page {
            state.last_page = ui.get_page();
            if state.last_page == 3 && ui.get_playlist_current() < 0 {
                // Covers for playlist mosaics may already be cached.
                state.publish_playlists(&ui);
            }
            if state.last_page == 5 {
                state.poll_slsk_downloads(&tx);
            }
        }
        // Downloads: closely while you look at them, now and then while one is going,
        // and once after connecting to pick up what's still running.
        let every = match (state.last_page == 5, state.slsk_active > 0) {
            (true, true) => 2,
            (true, false) => 4,
            (false, true) => 8,
            (false, false) if state.slsk_ended.is_none() => 30,
            _ => u64::MAX,
        };
        if state.slsk_poll_at.elapsed() >= Duration::from_secs(every) {
            state.poll_slsk_downloads(&tx);
        }
        let presence = (
            ui.get_discord_id().trim().to_owned(),
            ui.get_discord_image().trim().to_owned(),
            state.generation,
            ui.get_playing(),
        );
        if presence != last_presence {
            let update = if presence.3 && !presence.0.is_empty() {
                state
                    .queue
                    .get(state.current)
                    .map(|track| discord::Presence {
                        title: track.title.clone(),
                        artist: track.artist().to_owned(),
                        album: track.parent_title.clone(),
                    })
            } else {
                None
            };
            let _ = discord.send(discord::Update {
                id: presence.0.clone(),
                image: presence.1.clone(),
                presence: update,
                test: false,
            });
            last_presence = presence;
        }
        if let Some(message) = discord_messages.try_iter().last() {
            ui.set_discord_status(message.into());
        }
        state.preload_next(&ui, &tx);
        state.watch_playback(&ui, &tx);
        state.idle_upkeep(&ui);
        state.jam_tick(&ui, &tx);
        state.refresh_track_art(&ui, &tx);
        media.update(&ui, state.queue.get(state.current));
    });
    let tracks = local_entries(std::env::args_os().skip(1).map(PathBuf::from));
    if tracks.is_empty() {
        exit_state.borrow_mut().restore_playback(&ui);
    } else {
        exit_state
            .borrow_mut()
            .load_queue(&ui, &startup_tx, tracks, 0);
        ui.set_page(2);
    }
    // Show "Restart to update" once a new version has been downloaded.
    let update_timer = Timer::default();
    {
        let weak = ui.as_weak();
        update_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(version) = update::ready()
                && ui.get_update_ready().as_str() != version
            {
                ui.set_update_ready(version.into());
            }
            let status = update::status();
            if ui.get_update_status().as_str() != status {
                ui.set_update_status(status.into());
            }
        });
    }
    ui.on_check_for_updates(update::check_now);
    ui.on_restart_to_update(|| {
        update::request_restart();
        let _ = slint::quit_event_loop();
    });
    ui.run()?;
    // A failed save is no reason to skip the rest (saving tracks, leaving the
    // jam, restarting into an update).
    if let Err(error) = exit_state.borrow_mut().flush_session(&ui, true) {
        eprintln!("Sonic couldn't save the session: {error:#}");
    }
    // A save from just before quitting may still be on its way to disk.
    library::flush();
    exit_state.borrow().write_tracks_now();
    // Leave the jam on the way out.
    if let Some(jam) = exit_state.borrow().jam.clone()
        && jam.joined()
    {
        jam.leave_now();
    }
    // Let go of the single-instance lock (owned by the main timer) first so the
    // new copy can start.
    drop(timer);
    update::relaunch_if_requested();
    Ok(())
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

#[derive(Debug, PartialEq)]
enum QueueMove {
    /// The playing song keeps playing; it's now at this index.
    Follow(usize),
    /// Another song was dropped onto the playing spot: start it.
    PlayNow(usize),
}

/// After moving the queue row `from` to `to`, where the playing song (at
/// `current` before the move) ended up, or which song should start instead.
fn queue_after_move(current: usize, from: usize, to: usize) -> QueueMove {
    if from == current {
        QueueMove::Follow(to)
    } else if to == current && from > current {
        // Dragged up onto the playing row: it plays now; the old song is next.
        QueueMove::PlayNow(current)
    } else if from < current && to >= current {
        QueueMove::Follow(current - 1)
    } else if from > current && to < current {
        QueueMove::Follow(current + 1)
    } else {
        QueueMove::Follow(current)
    }
}

/// Puts `tracks` in the queue to play from `selected`, and returns the queue index
/// to start. With `keep_rest`, they replace only the current song, so whatever was
/// queued around it stays; otherwise they become the whole queue.
fn place_tracks(
    queue: &mut Vec<Entry>,
    current: usize,
    keep_rest: bool,
    tracks: Vec<Entry>,
    selected: usize,
) -> usize {
    if !keep_rest {
        *queue = tracks;
        return selected;
    }
    let current = current.min(queue.len());
    let end = (current + 1).min(queue.len());
    queue.splice(current..end, tracks);
    current + selected
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn songs(album: &str, count: usize) -> Vec<Entry> {
        (0..count)
            .map(|i| Entry {
                rating_key: format!("{album}{i}"),
                ..Entry::default()
            })
            .collect()
    }

    fn keys(queue: &[Entry]) -> Vec<&str> {
        queue.iter().map(|track| track.rating_key.as_str()).collect()
    }

    #[test]
    fn playing_another_album_replaces_a_plain_album_queue() {
        let mut queue = songs("a", 4);
        let start = place_tracks(&mut queue, 1, false, songs("b", 3), 2);
        assert_eq!(keys(&queue), ["b0", "b1", "b2"]);
        assert_eq!(start, 2);
    }

    #[test]
    fn playing_an_album_keeps_songs_queued_by_hand() {
        // Playing a0, with x0 and x1 added by hand after the album.
        let mut queue = songs("a", 2);
        queue.extend(songs("x", 2));
        let start = place_tracks(&mut queue, 0, true, songs("b", 3), 1);
        assert_eq!(keys(&queue), ["b0", "b1", "b2", "a1", "x0", "x1"]);
        assert_eq!(start, 1);
    }

    #[test]
    fn moving_queue_rows_keeps_the_playing_song() {
        // Playing index 3 of 10; moving later songs around doesn't touch it.
        assert_eq!(queue_after_move(3, 7, 5), QueueMove::Follow(3));
        // Moving an earlier (played) song after it shifts it back one.
        assert_eq!(queue_after_move(3, 1, 6), QueueMove::Follow(2));
        // Moving a later song before it shifts it forward one.
        assert_eq!(queue_after_move(3, 6, 1), QueueMove::Follow(4));
        // Moving the playing song itself.
        assert_eq!(queue_after_move(3, 3, 5), QueueMove::Follow(5));
        // Dropping a song onto the playing row plays it.
        assert_eq!(queue_after_move(3, 6, 3), QueueMove::PlayNow(3));
    }

    #[test]
    fn keeping_the_rest_of_an_empty_queue_just_plays_the_songs() {
        let mut queue = Vec::new();
        let start = place_tracks(&mut queue, 0, true, songs("b", 2), 1);
        assert_eq!(keys(&queue), ["b0", "b1"]);
        assert_eq!(start, 1);
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    #[test]
    fn original_default_theme_colors() {
        let [hue, saturation, lightness] = to_hsl([15, 23, 42]);
        assert_eq!(from_hsl(hue, saturation, lightness + 0.10), [28, 44, 80]);
        assert_eq!(from_hsl(hue, saturation, lightness + 0.16), [36, 56, 102]);
        assert_eq!(
            from_hsl(hue, (saturation + 0.15).min(0.8), lightness + 0.28),
            [38, 75, 162]
        );
    }

    #[test]
    fn album_themes_keep_controls_and_labels_readable() {
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let bg = [r, g, b];
                    let theme = theme_colors(bg, 0);
                    assert!(contrast(theme.accent_text, theme.accent) >= 4.5);
                    for surface in [bg, theme.surface, theme.hover, theme.selected] {
                        assert!(contrast(theme.text, surface) >= 4.5);
                        assert!(contrast(theme.muted, surface) >= 4.5);
                        assert!(contrast(theme.accent_ink, surface) >= 4.5);
                    }
                }
            }
        }
    }

    #[test]
    fn original_search_ignores_punctuation_and_matches_all_words() {
        assert!(library_matches(&["blink", "182"], "Blink-182"));
        assert!(!library_matches(&["blink", "182"], "Blink"));
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;
    use i_slint_backend_testing::ElementQuery;
    use slint::{
        LogicalPosition, PhysicalSize,
        platform::{PointerEventButton, WindowEvent},
    };

    fn drag(window: &slint::Window, start: LogicalPosition, distance: f32) {
        let end = LogicalPosition::new(start.x, start.y + distance);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button,
        });
        window.dispatch_event(WindowEvent::PointerMoved { position: end });
        window.dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button,
        });
    }

    fn click(window: &slint::Window, position: LogicalPosition, button: PointerEventButton) {
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
    }

    fn center(element: &i_slint_backend_testing::ElementHandle) -> LogicalPosition {
        let origin = element.absolute_position();
        let size = element.size();
        LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0)
    }

    fn grips(ui: &Sonic) -> Vec<i_slint_backend_testing::ElementHandle> {
        let mut handles = ElementQuery::from_root(ui)
            .match_accessible_label("Drag to reorder")
            .find_all();
        handles.sort_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
        handles
    }

    #[test]
    fn pointer_drag_reorders_tracks_and_playback_errors_can_be_dismissed() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Sonic::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1220, 760));
        ui.show().unwrap();
        let tracks =
            [("A", "First"), ("A", "Second"), ("B", "Third")].map(|(album, title)| QueueTrack {
                title: title.into(),
                album: album.into(),
                album_key: album.into(),
                ..QueueTrack::default()
            });
        let lines = queue_lines(&tracks, 0);
        let group_title = &lines[0];
        assert_eq!(
            (group_title.index, group_title.track.album.as_str()),
            (-1, "A")
        );
        ui.set_queue(ModelRc::new(VecModel::from(tracks.to_vec())));
        ui.set_queue_lines(ModelRc::new(VecModel::from(lines.clone())));
        ui.set_current_track(0);
        ui.set_page(2);
        ui.on_queue_drop_index(move |index, distance| {
            queue_drop_index(lines.iter().cloned(), index, distance)
        });
        let queue_move = Rc::new(std::cell::Cell::new(None));
        let result = queue_move.clone();
        ui.on_move_queue(move |row, delta| result.set(Some((row, delta))));
        // Space plays and pauses from anywhere, including after clicking a row.
        let toggles = Rc::new(std::cell::Cell::new(0));
        let counted = toggles.clone();
        ui.on_toggle_play(move || counted.set(counted.get() + 1));
        let space = |ui: &Sonic| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: " ".into() });
        };
        space(&ui);
        assert_eq!(toggles.get(), 1);
        // Only album-grouped rows get a drag handle, like the original Queue page.
        let handles = grips(&ui);
        assert_eq!(handles.len(), 2);
        let from = center(&handles[0]);
        drag(ui.window(), from, center(&handles[1]).y - from.y);
        assert_eq!(queue_move.get(), Some((0, 1)));

        // At rest a grouped row shows its duration; hovering swaps in the remove button.
        let removes = |ui: &Sonic| {
            ElementQuery::from_root(ui)
                .match_accessible_label("Remove from queue")
                .find_all()
                .into_iter()
                .filter(|e| e.absolute_position().x > 260.0)
                .count()
        };
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(1150.0, 700.0),
        });
        assert_eq!(removes(&ui), 0);
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(from.x + 200.0, from.y),
        });
        assert_eq!(removes(&ui), 1);
        // Right-clicking a Queue row opens Sonic's own menu with all three actions.
        ui.set_playlists(ModelRc::new(VecModel::from(vec![
            slint::SharedString::from("Fixture"),
        ])));
        let saved = Rc::new(std::cell::Cell::new(None));
        let result = saved.clone();
        ui.on_queue_track_action(move |row, action, playlist| {
            result.set(Some((row, action, playlist)))
        });
        let row = LogicalPosition::new(from.x + 200.0, from.y);
        click(
            ui.window(),
            LogicalPosition::new(row.x, center(&handles[1]).y),
            PointerEventButton::Left,
        );
        space(&ui);
        assert_eq!(
            toggles.get(),
            2,
            "Space still toggles after a row has focus"
        );
        click(ui.window(), row, PointerEventButton::Right);
        let item = |label: &str| {
            ElementQuery::from_root(&ui)
                .match_accessible_label(label)
                .find_first()
                .unwrap_or_else(|| panic!("menu item {label}"))
        };
        for label in ["Add to queue", "Shuffle play", "Add to playlist"] {
            item(label);
        }
        // A real pointer click on the item runs it and closes the menu.
        click(
            ui.window(),
            center(&item("Add to queue")),
            PointerEventButton::Left,
        );
        assert_eq!(saved.get(), Some((0, 1, -1)));
        assert!(
            ElementQuery::from_root(&ui)
                .match_accessible_label("Shuffle play")
                .find_first()
                .is_none()
        );
        // "Add to playlist" opens the picker, and choosing a playlist saves the row there.
        click(ui.window(), row, PointerEventButton::Right);
        click(
            ui.window(),
            center(&item("Add to playlist")),
            PointerEventButton::Left,
        );
        item("Fixture").invoke_accessible_default_action();
        assert_eq!(saved.get(), Some((0, 3, 0)));

        ui.set_page(3);
        ui.set_playlist_current(0);
        ui.set_playlist_name("Fixture".into());
        ui.set_playlist_items(ModelRc::new(VecModel::from(tracks.to_vec())));
        item("Playlist options").invoke_accessible_default_action();
        item("Edit playlist").invoke_accessible_default_action();
        let playlist_move = Rc::new(std::cell::Cell::new(None));
        let result = playlist_move.clone();
        ui.on_move_playlist_track(move |row, delta| result.set(Some((row, delta))));
        let handles = grips(&ui);
        assert_eq!(handles.len(), 3);
        let from = center(&handles[2]);
        drag(ui.window(), from, center(&handles[0]).y - from.y);
        assert_eq!(playlist_move.get(), Some((2, -2)));

        ui.set_page(0);
        ui.set_playback_error("Playback: test failure".into());
        ElementQuery::from_root(&ui)
            .match_accessible_label("Dismiss")
            .find_first()
            .expect("playback error is visible outside Settings")
            .invoke_accessible_default_action();
        assert!(ui.get_playback_error().is_empty());

        ui.set_sidebar_width(335.0);
        ui.window().set_size(PhysicalSize::new(800, 650));
        let now_playing = ElementQuery::from_root(&ui)
            .match_accessible_label("Now Playing")
            .find_all()
            .into_iter()
            .find(|item| item.absolute_position().y > 550.0)
            .expect("Now Playing stays available in the compact player");
        assert!(center(&now_playing).x < 800.0);
        now_playing.invoke_accessible_default_action();
        assert_eq!(ui.get_page(), 1);

        // Drive the real gallery with a small fixture, including its resize callback.
        ui.set_page(0);
        ui.set_albums(ModelRc::new(VecModel::from(
            (0..6)
                .map(|index| Album {
                    key: index.to_string().into(),
                    title: format!("Album {index}").into(),
                    ..Album::default()
                })
                .collect::<Vec<_>>(),
        )));
        let set_rows = |ui: &Sonic, columns: i32| {
            ui.set_album_rows(ModelRc::new(VecModel::from(
                (0..6)
                    .step_by(columns as usize)
                    .map(|offset| AlbumRow {
                        offset,
                        count: columns.min(6 - offset),
                        has_year: false,
                        heading: "".into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        };
        set_rows(&ui, 2);
        let weak = ui.as_weak();
        ui.on_request_visible_art(move |_, _, _, _, columns, _, _| {
            if let Some(ui) = weak.upgrade() {
                set_rows(&ui, columns);
            }
        });
        ui.set_connected(true);
        let album = |index| {
            ElementQuery::from_root(&ui)
                .match_accessible_label(&format!("Album {index}"))
                .find_first()
                .unwrap()
        };
        let initial = center(&album(0));
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
        assert!(center(&album(2)).y > initial.y);
        ui.window().set_size(PhysicalSize::new(1220, 760));
        let _ = center(&album(0));
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
        assert_eq!(center(&album(2)).y, center(&album(0)).y);

        let weak = ui.as_weak();
        ui.on_select_album(move |key| weak.unwrap().set_selected_key(key));
        let actions = Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = actions.clone();
        ui.on_album_action(move |key, action, _| observed.borrow_mut().push((key, action)));
        let location = center(&album(2));
        drag(ui.window(), location, 0.0);
        assert_eq!(ui.get_selected_key(), "2");
        assert!(actions.borrow().is_empty());
        drag(ui.window(), location, 0.0);
        assert_eq!(actions.borrow().as_slice(), &[("2".into(), 0)]);
        // Album tiles use the same menu: Shuffle play sends action 2 for that album.
        click(ui.window(), location, PointerEventButton::Right);
        let shuffle = ElementQuery::from_root(&ui)
            .match_accessible_label("Shuffle play")
            .find_first()
            .expect("album menu");
        click(ui.window(), center(&shuffle), PointerEventButton::Left);
        assert_eq!(actions.borrow().last(), Some(&("2".into(), 2)));

        let query = Rc::new(std::cell::RefCell::new(slint::SharedString::default()));
        let typed = query.clone();
        ui.on_search(move |text| *typed.borrow_mut() = text);
        let search = ElementQuery::from_root(&ui)
            .match_accessible_label("Search songs and albums…")
            .find_first()
            .expect("themed search input");
        drag(ui.window(), center(&search), 0.0);
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
        assert_eq!(query.borrow().as_str(), "a");
        // While typing in search, Space types a space instead of pausing.
        let before = toggles.get();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
        assert_eq!(toggles.get(), before);
        assert_eq!(query.borrow().as_str(), "a ");

        ui.set_page(4);
        let weak = ui.as_weak();
        ui.on_eq_level(move |gain| weak.unwrap().set_eq_preamp(gain));
        let preamp = ElementQuery::from_root(&ui)
            .match_accessible_label("Preamp gain")
            .find_first()
            .expect("preamp slider in Playback settings");
        let start = preamp.absolute_position();
        let size = preamp.size();
        for (fraction, expected) in [(0.25, -6.0), (0.75, 6.0)] {
            let position =
                LogicalPosition::new(start.x + size.width * fraction, start.y + size.height / 2.0);
            drag(ui.window(), position, 0.0);
            assert_eq!(ui.get_eq_preamp(), expected);
        }
    }
}
