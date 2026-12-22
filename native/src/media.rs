use crate::{Sonic, plex::Entry};
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use std::time::Duration;

#[derive(Default)]
pub struct Media {
    controls: Option<MediaControls>,
    attempted: bool,
    key: String,
    /// The cover last handed to Windows. Covers arrive after the song starts (and
    /// a sharper copy after a smaller one), so whenever it changes it's sent again.
    sent_art: Option<slint::Image>,
    /// The cover file last written (a new name each time, so Windows doesn't show
    /// a cached older one).
    art_file: Option<std::path::PathBuf>,
    art_files: u32,
    last: Option<MediaPlayback>,
}

impl Media {
    pub fn update(&mut self, ui: &Sonic, track: Option<&Entry>) {
        // Register with Windows as soon as there is something to play, so media keys and
        // the system media flyout work even when Sonic starts with a paused track.
        if !self.attempted && (ui.get_playing() || track.is_some()) {
            self.controls = connect(ui);
            self.attempted = true;
        }
        let Some(controls) = &mut self.controls else {
            return;
        };
        if let Some(track) = track {
            let art = ui.get_playing_art();
            let wanted = self.sent_art.as_ref() != Some(&art);
            let cover = if wanted && art.size().width > 0 {
                self.art_files += 1;
                cover_file(ui, self.art_files)
            } else {
                None
            };
            if track.rating_key != self.key || cover.is_some() {
                let url = cover
                    .as_ref()
                    .map(|path| format!("file://{}", path.display()));
                let metadata = MediaMetadata {
                    title: Some(&track.title),
                    artist: Some(track.artist()),
                    album: Some(&track.parent_title),
                    duration: Some(Duration::from_millis(track.duration)),
                    cover_url: url.as_deref(),
                };
                if controls.set_metadata(metadata).is_ok() {
                    self.key.clone_from(&track.rating_key);
                    if let Some(path) = cover {
                        self.sent_art = Some(art);
                        if let Some(old) = self.art_file.replace(path) {
                            let _ = std::fs::remove_file(old);
                        }
                    }
                } else if let Some(path) = cover {
                    // Don't write the file again every tick while Windows refuses.
                    self.sent_art = Some(art);
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let progress = Some(MediaPosition(Duration::from_secs(
            ui.get_position().max(0.0) as u64,
        )));
        let current = if track.is_none() {
            MediaPlayback::Stopped
        } else if ui.get_playing() {
            MediaPlayback::Playing { progress }
        } else {
            MediaPlayback::Paused { progress }
        };
        if self.last.as_ref() != Some(&current) && controls.set_playback(current.clone()).is_ok() {
            self.last = Some(current);
        }
    }
}

/// Writes the now-playing cover to a temp file for the system media flyout (a
/// JPEG: much quicker to write than a PNG, and this runs on the UI thread).
fn cover_file(ui: &Sonic, number: u32) -> Option<std::path::PathBuf> {
    let art = ui.get_playing_art().to_rgba8()?;
    if art.width() == 0 || art.height() == 0 {
        return None;
    }
    let rgba = image::RgbaImage::from_raw(art.width(), art.height(), art.as_bytes().to_vec())?;
    let rgb = image::DynamicImage::ImageRgba8(rgba).into_rgb8();
    let path = std::env::temp_dir().join(format!("sonic-cover-{}-{number}.jpg", std::process::id()));
    let file = std::fs::File::create(&path).ok()?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), 90)
        .encode_image(&rgb)
        .ok()?;
    Some(path)
}

/// Whether there's a desktop session bus for media keys. The media library
/// panics without one (a bare window manager, a container).
#[cfg(target_os = "linux")]
fn session_bus_running() -> bool {
    use std::os::unix::{ffi::OsStrExt, net::UnixStream};
    if let Ok(address) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        && !address.is_empty()
    {
        // Only plain socket paths can be checked; trust the other kinds.
        return address.split(';').any(|one| match one.strip_prefix("unix:path=") {
            Some(path) => UnixStream::connect(path.split(',').next().unwrap_or(path)).is_ok(),
            None => !one.is_empty(),
        });
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.as_bytes().is_empty())
        .is_some_and(|dir| UnixStream::connect(std::path::Path::new(&dir).join("bus")).is_ok())
}

fn connect(ui: &Sonic) -> Option<MediaControls> {
    #[cfg(target_os = "linux")]
    if !session_bus_running() {
        return None;
    }
    #[cfg(windows)]
    let hwnd = {
        let handle = ui.window().window_handle();
        let RawWindowHandle::Win32(handle) = handle.window_handle().ok()?.as_raw() else {
            return None;
        };
        Some(handle.hwnd.get() as *mut _)
    };
    #[cfg(not(windows))]
    let hwnd = None;
    let mut controls = MediaControls::new(PlatformConfig {
        dbus_name: "sonic",
        display_name: "Sonic",
        hwnd,
    })
    .ok()?;
    let window = ui.as_weak();
    controls
        .attach(move |event| {
            let _ = window.upgrade_in_event_loop(move |ui| match event {
                MediaControlEvent::Play if !ui.get_playing() => ui.invoke_toggle_play(),
                MediaControlEvent::Pause if ui.get_playing() => ui.invoke_toggle_play(),
                MediaControlEvent::Toggle => ui.invoke_toggle_play(),
                MediaControlEvent::Next => ui.invoke_next_track(),
                MediaControlEvent::Previous => ui.invoke_previous_track(),
                MediaControlEvent::Stop => {
                    if ui.get_playing() {
                        ui.invoke_toggle_play();
                    }
                    if ui.get_duration() > 0.0 {
                        ui.invoke_seek(0.0);
                    }
                }
                MediaControlEvent::SetPosition(position) => {
                    ui.invoke_seek(position.0.as_secs_f32())
                }
                MediaControlEvent::Seek(direction) => {
                    let delta = if direction == SeekDirection::Forward {
                        10.0
                    } else {
                        -10.0
                    };
                    ui.invoke_seek((ui.get_position() + delta).clamp(0.0, ui.get_duration()));
                }
                _ => {}
            });
        })
        .ok()?;
    Some(controls)
}
