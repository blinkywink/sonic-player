//! Previous, play/pause and next on Sonic's taskbar preview (hover the taskbar icon).
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::{null, null_mut},
    rc::Rc,
    sync::OnceLock,
};
use windows_sys::{
    Win32::{
        Foundation::*,
        System::{Com::*, Registry::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{GUID, HRESULT, w},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Previous = 1,
    PlayPause = 2,
    Next = 3,
}

const TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
const ITASKBAR_LIST3: GUID = GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);

type SetButtons = unsafe extern "system" fn(*mut c_void, HWND, u32, *const THUMBBUTTON) -> HRESULT;

/// The start of ITaskbarList3's method table, up to the calls used here.
#[repr(C)]
struct Methods {
    unknown: [usize; 3],
    init: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    other: [usize; 11],
    add_buttons: SetButtons,
    update_buttons: SetButtons,
}

/// Previous, play, pause and next, drawn for a dark and a light taskbar.
type Icons = [[HICON; 4]; 2];

#[derive(Clone, Copy)]
struct Bar {
    list: *mut *const Methods,
    hwnd: HWND,
    icons: Icons,
}

// Only the window's own thread uses these. Nothing stays borrowed while Windows is
// called: it can send the window messages in the middle of a call.
thread_local! {
    static BAR: Cell<Option<Bar>> = const { Cell::new(None) };
    /// (playing, something to play), as the buttons show it.
    static SHOWN: Cell<(bool, bool)> = const { Cell::new((false, false)) };
    static PRESSED: RefCell<Option<Rc<dyn Fn(Button)>>> = const { RefCell::new(None) };
}

/// Puts the buttons on the window's preview. `pressed` runs inside the window's message
/// handler, so it should only queue the work.
pub fn attach(hwnd: HWND, pressed: impl Fn(Button) + 'static) {
    PRESSED.set(Some(Rc::new(pressed)));
    unsafe {
        let mut list: *mut *const Methods = null_mut();
        let made = CoCreateInstance(
            &TASKBAR_LIST,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &ITASKBAR_LIST3,
            (&raw mut list).cast(),
        );
        if made < 0 || list.is_null() || ((**list).init)(list.cast()) < 0 {
            return;
        }
        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        let icons = [255, 0].map(|shade| [0, 1, 2, 3].map(|glyph| icon(glyph, size, shade)));
        BAR.set(Some(Bar { list, hwnd, icons }));
    }
    // The taskbar button is usually there already; if not, `message` adds them later.
    refresh(true);
}

/// Shows play or pause, and greys the buttons out when there's nothing to play.
pub fn show(playing: bool, has_track: bool) {
    if SHOWN.replace((playing, has_track)) != (playing, has_track) {
        refresh(false);
    }
}

/// Looks at a window message; true when it was a press of one of the buttons.
pub fn message(message: u32, wparam: WPARAM) -> bool {
    static CREATED: OnceLock<u32> = OnceLock::new();
    let created = *CREATED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) });
    if message == created {
        // A new taskbar button: at first, back from the tray, or after Explorer restarts.
        refresh(true);
    } else if message == WM_SETTINGCHANGE {
        // The taskbar may have turned light or dark.
        refresh(false);
    } else if message == WM_COMMAND && (wparam >> 16) as u32 & 0xffff == THBN_CLICKED {
        let button = match wparam & 0xffff {
            1 => Button::Previous,
            2 => Button::PlayPause,
            3 => Button::Next,
            _ => return false,
        };
        let pressed = PRESSED.with_borrow(Clone::clone);
        if let Some(pressed) = pressed {
            pressed(button);
        }
        return true;
    }
    false
}

/// Adds the buttons (a taskbar button takes them once) or updates them.
fn refresh(add: bool) -> bool {
    let Some(bar) = BAR.get() else { return false };
    let (playing, has_track) = SHOWN.get();
    let icons = bar.icons[light_taskbar() as usize];
    let buttons = [
        (Button::Previous, icons[0], "Previous"),
        (Button::PlayPause, icons[1 + playing as usize], if playing { "Pause" } else { "Play" }),
        (Button::Next, icons[3], "Next"),
    ]
    .map(|(button, icon, tip)| {
        let mut out = THUMBBUTTON {
            dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
            iId: button as u32,
            hIcon: icon,
            dwFlags: if has_track { THBF_ENABLED } else { THBF_DISABLED },
            ..Default::default()
        };
        for (to, from) in out.szTip.iter_mut().zip(tip.encode_utf16()) {
            *to = from;
        }
        out
    });
    unsafe {
        let methods = &**bar.list;
        let count = buttons.len() as u32;
        (add && (methods.add_buttons)(bar.list.cast(), bar.hwnd, count, buttons.as_ptr()) >= 0)
            || (methods.update_buttons)(bar.list.cast(), bar.hwnd, count, buttons.as_ptr()) >= 0
    }
}

fn light_taskbar() -> bool {
    let (mut value, mut size) = (0u32, 4u32);
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast(),
            &mut size,
        ) == ERROR_SUCCESS
            && value != 0
    }
}

/// Whether a point of the 24 x 24 drawing is inside the glyph (the shapes of icons/*.svg).
fn inside(glyph: usize, x: f32, y: f32) -> bool {
    let bar = |left: f32, right: f32, top: f32| (left..right).contains(&x) && (top..24.0 - top).contains(&y);
    let arrow = |x: f32, from: f32, tip: f32| x >= from && (y - 12.0).abs() <= 7.0 * (tip - x) / (tip - from);
    match glyph {
        0 => bar(5.0, 7.0, 5.0) || arrow(24.0 - x, 5.0, 16.0),
        1 => arrow(x, 8.0, 19.0),
        2 => bar(6.0, 10.0, 4.0) || bar(14.0, 18.0, 4.0),
        _ => bar(17.0, 19.0, 5.0) || arrow(x, 5.0, 16.0),
    }
}

/// The glyph as blue, green, red, alpha bytes with smooth edges.
fn pixels(glyph: usize, size: i32, shade: u8) -> Vec<u8> {
    const FINE: i32 = 8;
    let scale = 24.0 / (size * FINE) as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let hits = (0..FINE * FINE)
                .filter(|i| {
                    let (fx, fy) = (x * FINE + i % FINE, y * FINE + i / FINE);
                    inside(glyph, (fx as f32 + 0.5) * scale, (fy as f32 + 0.5) * scale)
                })
                .count() as i32;
            out.extend([shade, shade, shade, (hits * 255 / (FINE * FINE)) as u8]);
        }
    }
    out
}

unsafe fn icon(glyph: usize, size: i32, shade: u8) -> HICON {
    let color = pixels(glyph, size, shade);
    let mask = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
    unsafe { CreateIcon(null_mut(), size, size, 1, 32, mask.as_ptr(), color.as_ptr()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs_are_drawn() {
        for glyph in 0..4 {
            let drawn = pixels(glyph, 16, 255);
            assert_eq!(drawn.len(), 16 * 16 * 4);
            let solid = drawn.chunks(4).filter(|p| p[3] == 255).count();
            assert!((20..130).contains(&solid), "glyph {glyph}: {solid}");
            assert_eq!(drawn[3], 0, "the corner is clear");
        }
    }

    /// Opens a real window for a moment, so it only runs when asked for.
    #[test]
    #[ignore]
    fn buttons_on_a_real_window() {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
            if message(m, w) { 0 } else { unsafe { DefSubclassProc(h, m, w, l) } }
        }
        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            let hwnd = CreateWindowExW(0, w!("STATIC"), w!("Sonic test"), style, 50, 50, 300, 200, null_mut(), null_mut(), null_mut(), null());
            assert!(!hwnd.is_null());
            SetWindowSubclass(hwnd, Some(proc), 1, 0);
            let pressed = Rc::new(RefCell::new(Vec::new()));
            let log = pressed.clone();
            attach(hwnd, move |button| log.borrow_mut().push(button));
            assert!(BAR.get().is_some(), "no taskbar");
            assert!(BAR.get().unwrap().icons.iter().flatten().all(|icon| !icon.is_null()));
            let start = std::time::Instant::now();
            while start.elapsed().as_millis() < 1500 {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            show(true, true);
            assert!(refresh(false), "Windows refused the buttons");
            for id in 1..=3 {
                SendMessageW(hwnd, WM_COMMAND, (THBN_CLICKED as usize) << 16 | id, 0);
            }
            assert_eq!(*pressed.borrow(), [Button::Previous, Button::PlayPause, Button::Next]);
            if let Ok(hold) = std::env::var("HOLD") {
                std::thread::sleep(std::time::Duration::from_secs(hold.parse().unwrap()));
            }
            DestroyWindow(hwnd);
        }
    }
}
