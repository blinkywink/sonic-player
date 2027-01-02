//! Pictures of every screen with made-up music, for looking the design over:
//! `cargo test --release -- --ignored pictures`, written to target/pictures.
use super::*;
use slint::platform::{
    Platform, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{PhysicalSize, Rgb8Pixel};

struct Shots(Rc<MinimalSoftwareWindow>, Instant);

impl Platform for Shots {
    fn create_window_adapter(&self) -> std::result::Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.elapsed()
    }
}

fn cover(seed: u32) -> Image {
    let color = |shift: u32| (seed.wrapping_mul(2654435761).rotate_left(shift) % 200 + 30) as f32;
    let (top, low) = ([color(3), color(11), color(19)], [color(23), color(7), color(29)]);
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(300, 300);
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i % 300) as f32, (i / 300) as f32);
        let ring = ((x - 150.0).hypot(y - 150.0) as u32 / (18 + seed % 20)) % 2;
        let t = (x + y) / 600.0;
        let mix = |k: usize| (top[k] * (1.0 - t) + low[k] * t) as u8 / if ring == 0 { 1 } else { 2 };
        *pixel = Rgb8Pixel::new(mix(0), mix(1), mix(2));
    }
    Image::from_rgb8(pixels)
}

fn shoot(window: &MinimalSoftwareWindow, size: PhysicalSize, name: &str) {
    // Once to build what's new on screen, then long enough for it to fade in.
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
    for _ in 0..25 {
        window.draw_if_needed(|renderer| {
            renderer.render(pixels.make_mut_slice(), size.width as usize);
        });
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(20));
    }
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(pixels.make_mut_slice(), size.width as usize);
    });
    std::fs::create_dir_all("target/pictures").unwrap();
    image::save_buffer(format!("target/pictures/{name}.png"), pixels.as_bytes(), size.width, size.height, image::ExtendedColorType::Rgb8).unwrap();
}

fn list<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

const ALBUMS: [(&str, &str); 9] = [
    ("Paper Lanterns", "The Night Ferry"), ("Slow Weather", "Mara Quill"), ("An Unreasonably Long Album Title That Keeps Going", "Orbit & the Satellites"),
    ("Glasshouse", "Nine Rivers"), ("Low Tide", "Mara Quill"), ("Signals", "Paper Cities"), ("Afterglow (Deluxe)", "Velvet Arcade"), ("Home Movies", "June Harbor"), ("Static Bloom", "Velvet Arcade"),
];

fn results() -> ModelRc<SlskItem> {
    list(ALBUMS.iter().enumerate().map(|(i, (title, artist))| SlskItem {
        index: i as i32, title: (*title).into(), subtitle: format!("{artist} · 2024 · {} songs", 8 + i).into(), cover: cover(i as u32 + 1),
        state: ["", "busy", "added", "owned", "", "", "", "", ""][i].into(), ..Default::default()
    }).collect())
}

fn downloads() -> ModelRc<SlskDownloadItem> {
    list([("Slow Weather", "7 of 12 songs", "working", 58.0), ("Signals", "Looking for the 3 missing songs", "waiting", 75.0), ("Low Tide", "Added to your library", "done", 100.0), ("Glasshouse", "Nobody has it right now", "failed", 0.0)]
        .iter().enumerate().map(|(i, (title, detail, status, percent))| SlskDownloadItem {
            id: i.to_string().into(), title: (*title).into(), detail: (*detail).into(), status: (*status).into(), percent: *percent, cover: cover(i as u32 + 2),
        }).collect())
}

fn choices() -> ModelRc<CoverChoice> {
    list((0..6).map(|i| CoverChoice { index: i, title: "Slow Weather".into(), artist: "Mara Quill".into(), year: "2024".into(), size: "3000 × 3000".into(), art: cover(i as u32 + 30) }).collect())
}

#[test]
#[ignore]
fn pictures() {
    let size = PhysicalSize::new(390, 844);
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Shots(window.clone(), Instant::now()))).unwrap();
    let ui = MobileApp::new().unwrap();
    ui.show().unwrap();
    window.set_size(size);
    let shot = |name: &str| shoot(&window, size, &format!("phone-{name}"));
    shot("00-welcome");
    ui.set_signed_in(true);
    shot("01-loading-library");
    ui.set_albums(list((0..36).map(|i| { let (title, artist) = ALBUMS[i % 9]; AlbumItem { key: i.to_string().into(), title: title.into(), artist: artist.into(), art: cover(i as u32 + 1) } }).collect()));
    ui.set_album_rows(list((0..12).map(|r| AlbumRow { items: list((0..3).map(|c| r * 3 + c).collect()) }).collect()));
    ui.set_has_track(true); ui.set_playing(true); ui.set_now_title("Carousel".into()); ui.set_now_artist("The Night Ferry".into()); ui.set_now_album("Paper Lanterns".into()); ui.set_now_art(cover(1)); ui.set_position(81.0); ui.set_duration(222.0);
    shot("02-library");
    ui.set_album_title("Slow Weather".into()); ui.set_album_artist("Mara Quill".into()); ui.set_album_year("2024".into()); ui.set_album_summary("12 songs, 44 min".into()); ui.set_album_art(cover(2));
    ui.set_screen(1); ui.set_tracks_loading(true); shot("03-album-loading"); ui.set_tracks_loading(false);
    ui.set_tracks(list((0..12).map(|i| TrackItem { number: (i + 1).to_string().into(), title: ["First Light", "Carousel", "Everything We Said Before the Lights Went Out", "Undertow"][i % 4].into(), time: "3:42".into(), current: i == 1 }).collect()));
    shot("04-album");
    window.dispatch_event(slint::platform::WindowEvent::PointerScrolled { position: slint::LogicalPosition::new(195.0, 500.0), delta_x: 0.0, delta_y: -9000.0 });
    shot("04b-album-end");
    ui.set_screen(2); shot("05-queue-empty");
    ui.set_queue(list((0..14).map(|i| { let (_, artist) = ALBUMS[i / 5]; QueueItem { title: ["First Light", "Carousel", "Undertow"][i % 3].into(), artist: artist.into(), art: cover(i as u32 / 5 + 1), current: i == 1 } }).collect()));
    shot("06-queue");
    ui.set_screen(3); shot("07-settings");
    ui.set_screen(4); ui.set_lyrics_status("No lyrics for this song.".into()); shot("08-lyrics-none");
    ui.set_lyrics(list((0..12).map(|i| LyricItem { text: ["The harbor lights are turning", "And I can hear the sea", "Somewhere a radio is playing"][i % 3].into(), time: i as f32 * 5.0, y: i as f32 * 60.0, height: 60.0 }).collect())); ui.set_lyrics_synced(true); ui.set_lyric_index(3); shot("09-lyrics");
    ui.set_screen(5); shot("10-add-empty");
    ui.set_slsk_query("slow weather".into()); ui.set_slsk_searching(true); shot("11-add-searching"); ui.set_slsk_searching(false);
    ui.set_slsk_results(results()); ui.set_slsk_status("9 albums".into()); shot("12-add-results");
    ui.set_slsk_downloads(downloads()); ui.set_slsk_active(2); ui.set_slsk_finished(true); shot("13-add-downloads");
    ui.set_delete_title("Delete “Slow Weather”?".into()); ui.set_delete_open(true); shot("14-delete"); ui.set_delete_open(false);
    ui.set_cover_picker_title("Slow Weather".into()); ui.set_cover_picker_open(true); ui.set_cover_choices(choices()); shot("15-covers");
}
