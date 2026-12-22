use crate::plex::Entry;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{BufReader, Write},
    path::PathBuf,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Playlist {
    pub name: String,
    pub items: Vec<Entry>,
    pub server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cover: Vec<u8>,
}

/// Where the window was, in physical pixels: the size inside the frame and the
/// frame's top left corner. While maximized, these stay at the size to go back to.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Preferences {
    /// None until Sonic has been opened once.
    pub window: Option<WindowPlace>,
    pub theme: String,
    pub text_mode: i32,
    pub auto_art_theme: bool,
    pub sidebar: f32,
    pub track_panel: f32,
    pub lock_layout: bool,
    pub list_view: bool,
    pub local_enabled: bool,
    pub volume: f32,
    pub muted: bool,
    pub shuffled: bool,
    pub repeat_mode: i32,
    pub eq_gains: [f32; 20],
    pub eq_preamp: f32,
    pub eq_preset: i32,
    pub normalizer: bool,
    pub font: i32,
    pub discord_id: String,
    pub discord_image: String,
    pub streaming_local: i32,
    pub streaming_remote: i32,
    /// Look up lyrics on LRCLIB when a track has none of its own.
    pub online_lyrics: bool,
    /// Plex music libraries to show (section keys); empty shows all of them.
    pub plex_libraries: Vec<String>,
    /// Plex server address to try when away from home (e.g. "203.0.113.7:25565").
    pub plex_address: String,
    /// Output device by name; empty follows the system default.
    pub audio_device: String,
    /// Folders local files are loaded from; empty uses Music\SonicMusic.
    pub local_folders: Vec<String>,
    /// The album-art theme color of the last song, shown again on the next launch.
    pub art_theme: Option<[u8; 3]>,
    /// Closing the window keeps Sonic playing in the tray (Windows); off quits.
    pub close_to_tray: bool,
    /// Draw with the GPU (smooth scrolling). Off by default: the CPU renderer uses
    /// far less memory (about 40 MB instead of 300+ on integrated graphics).
    pub gpu_rendering: bool,
    /// Listen along: your name and picture (small JPEG, base64), the relay address
    /// for when you're away from home, and this install's id.
    pub jam_name: String,
    pub jam_avatar: String,
    pub jam_server: String,
    pub jam_client: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            window: None,
            theme: "#0f172a".into(),
            text_mode: 0,
            auto_art_theme: false,
            sidebar: 260.0,
            track_panel: 245.0,
            lock_layout: true,
            list_view: false,
            local_enabled: false,
            volume: 1.0,
            muted: false,
            shuffled: false,
            repeat_mode: 0,
            eq_gains: [0.0; 20],
            eq_preamp: 0.0,
            eq_preset: 0,
            normalizer: true,
            font: 0,
            discord_id: String::new(),
            discord_image: String::new(),
            streaming_local: 2,
            streaming_remote: 2,
            online_lyrics: true,
            plex_libraries: Vec::new(),
            plex_address: String::new(),
            audio_device: String::new(),
            local_folders: Vec::new(),
            art_theme: None,
            close_to_tray: true,
            gpu_rendering: false,
            jam_name: String::new(),
            jam_avatar: String::new(),
            jam_server: String::new(),
            jam_client: String::new(),
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct PlaybackSnapshot {
    pub queue: Vec<Entry>,
    pub current: usize,
    pub server_id: Option<String>,
    #[serde(default)]
    pub original_order: Vec<String>,
    /// Seconds into the current track when the session was saved.
    #[serde(default)]
    pub position: f32,
    /// The queue was changed by hand, not just an album that was played.
    #[serde(default)]
    pub edited: bool,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LibraryData {
    pub playlists: Vec<Playlist>,
    pub preferences: Preferences,
    pub playback: Option<PlaybackSnapshot>,
}

pub fn path() -> Option<PathBuf> {
    if cfg!(windows) {
        env::var_os("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("Sonic").join("library.json"))
    } else if cfg!(target_os = "macos") {
        env::var_os("HOME")
            .map(|base| PathBuf::from(base).join("Library/Application Support/Sonic/library.json"))
    } else {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .map(|base| base.join("sonic/library.json"))
    }
}

pub fn load() -> Result<LibraryData> {
    let path = path().context("No user data directory")?;
    match fs::File::open(path) {
        Ok(file) => {
            serde_json::from_reader(BufReader::new(file)).context("Reading saved Sonic data")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LibraryData::default()),
        Err(error) => Err(error.into()),
    }
}

/// Moves saved data that can't be understood (a damaged file) out of the way, so
/// Sonic can start fresh and save again. Returns where it went. Nothing is moved
/// when the file just couldn't be read this time.
pub fn set_aside_damaged(error: &anyhow::Error) -> Option<PathBuf> {
    let damaged = error
        .downcast_ref::<serde_json::Error>()
        .is_some_and(|error| !error.is_io());
    if !damaged {
        return None;
    }
    let path = path()?;
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or(0);
    let aside = path.with_file_name(format!("library-damaged-{when}.json"));
    fs::rename(&path, &aside).ok()?;
    Some(aside)
}

/// Each save gets the next number; a write never replaces a newer one on disk.
static SAVES: AtomicU64 = AtomicU64::new(0);
/// The newest save written, held while writing.
static WRITTEN: Mutex<u64> = Mutex::new(0);
/// The newest save waiting for the background writer.
static PENDING: Mutex<Option<(u64, Vec<u8>)>> = Mutex::new(None);
static WAITING: Condvar = Condvar::new();

pub fn save(data: &LibraryData) -> Result<()> {
    let number = SAVES.fetch_add(1, Ordering::AcqRel) + 1;
    write(number, &serde_json::to_vec(data)?)
}

/// Saves without waiting for the disk: the JSON is made here, and written on a
/// background thread (the write and flush to disk can take a while, and this is
/// called every few seconds while music plays). Only the newest is written.
pub fn save_in_background(data: &LibraryData) -> Result<()> {
    static WRITER: std::sync::Once = std::sync::Once::new();
    let bytes = serde_json::to_vec(data)?;
    let number = SAVES.fetch_add(1, Ordering::AcqRel) + 1;
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((number, bytes));
    WAITING.notify_one();
    WRITER.call_once(|| {
        std::thread::spawn(|| {
            loop {
                let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
                let (number, bytes) = loop {
                    if let Some(next) = pending.take() {
                        break next;
                    }
                    pending = WAITING.wait(pending).unwrap_or_else(|e| e.into_inner());
                };
                // Hold the write lock before letting go of the pending one, so
                // `flush` never sees "nothing pending" while this hasn't started.
                let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
                drop(pending);
                let _ = write_locked(&mut written, number, &bytes);
            }
        });
    });
    Ok(())
}

/// Waits until a background save in progress (or waiting) is on disk.
pub fn flush() {
    loop {
        let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_none() {
            break;
        }
        drop(pending);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    drop(WRITTEN.lock());
}

fn write(number: u64, bytes: &[u8]) -> Result<()> {
    let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    write_locked(&mut written, number, bytes)
}

fn write_locked(written: &mut u64, number: u64, bytes: &[u8]) -> Result<()> {
    if number <= *written {
        return Ok(()); // A newer save is already on disk.
    }
    let path = path().context("No user data directory")?;
    let parent = path.parent().context("No parent directory")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file_mut().write_all(bytes)?;
    file.as_file_mut().sync_all()?;
    file.persist(path)?;
    *written = number;
    Ok(())
}
