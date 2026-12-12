//! Plain Win32 UI: one small window (servers, channels, who's in them) and an
//! always-on-top, click-through overlay that shows who is talking.
//! No browser engine, no GPU, no framework — that's where the RAM saving is.

#![allow(clippy::missing_safety_doc)]

use crate::state::{self, state, Cmd, MicMode};
use crate::paint;
use crate::store;
use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_LEFT};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const ID_STATUS: i32 = 100;
const ID_TOKEN: i32 = 101;
const ID_LOGIN: i32 = 102;
const ID_GUILD: i32 = 103;
const ID_LIST: i32 = 104;
const ID_JOIN: i32 = 105;
const ID_MUTE: i32 = 106;
const ID_DEAF: i32 = 107;
const ID_MODE: i32 = 108;
const ID_KEY: i32 = 109;
const ID_SENS: i32 = 110;
const ID_OVERLAY: i32 = 111;
const ID_SPK: i32 = 112;
const ID_TOP: i32 = 113;
const ID_NS: i32 = 114;
const ID_AGC: i32 = 115;
const ID_MIC: i32 = 116;
const ID_SPKDEV: i32 = 117;
const ID_VOL: i32 = 118;
const ID_NSLVL: i32 = 119;
const ID_LIVE: i32 = 120;
const ID_LOGOUT: i32 = 121;
const ID_CHAT: i32 = 122;
const ID_UPDATE: i32 = 123;
const ID_OVCLEAR: i32 = 124;
const ID_OVMOVE: i32 = 125;
const ID_PRESENCE: i32 = 126;
const ID_AINS: i32 = 127;

const TIMER_REFRESH: usize = 1;
const TIMER_TOPMOST: usize = 2;

const OVERLAY_NAMES: [&str; 7] = [
    "Off",
    "Top-left",
    "Top-right",
    "Bottom-left",
    "Bottom-right",
    "Left-middle",
    "Custom spot (Move)",
];

#[derive(Clone, PartialEq)]
enum RowKind {
    Chan,
    Member,
}

#[derive(Clone, PartialEq)]
struct Row {
    kind: RowKind,
    id: u64,
    channel: u64,
    text: String,
    talking: bool,
    dim: bool,
    here: bool,
    live: bool,
    /// Watching our stream: small soft cyan triangle after the name.
    viewer: bool,
    /// 0 = nothing, 1 = muted, 2 = deafened (red mark after the name).
    voice_icon: u8,
}

struct Ui {
    hwnd: HWND,
    overlay: HWND,
    c: [HWND; 28],
    font: HFONT,
    bold: HFONT,
    ofont: HFONT,
    /// Small bold font for the "LIVE" tag.
    tagfont: HFONT,
    /// Viewer control panel text (grayscale smoothing, for the painter).
    vfont: HFONT,
    dpi: i32,
    rows: Vec<Row>,
    guild_cache: Vec<(u64, String)>,
    status_cache: String,
    /// Picture arrivals already shown (see avatar::generation).
    pics_seen: u64,
    overlay_lines: Vec<OvLine>,
    /// Set once we've started the updated exe.
    restarting: bool,
    logged_in_shown: Option<bool>,
    keep_on_top: bool,
    dev_cache: (Vec<String>, Vec<String>),
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// tinycord's own icon (resource 1 in the .exe), at the normal size.
pub(crate) fn app_icon() -> HICON {
    unsafe {
        let h = LoadIconW(GetModuleHandleW(null()), 1 as *const u16);
        if h.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            h
        }
    }
}

/// Crisp title-bar and taskbar icons for a window (exact sizes, not scaled).
pub(crate) unsafe fn set_icons(hwnd: HWND) {
    let hinst = GetModuleHandleW(null());
    for (kind, cx, cy) in [
        (ICON_SMALL, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)),
        (ICON_BIG, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)),
    ] {
        let h = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR);
        if !h.is_null() {
            SendMessageW(hwnd, WM_SETICON, kind as usize, h as isize);
        }
    }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// (main window, normal font, dpi) for the other windows.
pub(crate) fn main_info() -> Option<(HWND, HFONT, i32)> {
    with_ui(|u| (u.hwnd, u.font, u.dpi))
}

/// The overlay is being dragged into place (Move button). An atomic, so
/// the overlay's hit-testing never has to borrow the UI state.
static OV_MOVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    /// A ping shown as a card on the overlay (cleared by OVERLAY_NOTE_TIMER).
    static NOTE: RefCell<Option<state::Ping>> = const { RefCell::new(None) };
}

/// How long a ping card stays on the overlay.
const OVERLAY_NOTE_MS: u32 = 6000;
const OVERLAY_NOTE_TIMER: usize = 7;

/// Show a ping on the overlay for a few seconds (UI thread).
pub fn show_ping(p: &state::Ping) {
    if state().overlay == 0 {
        return;
    }
    NOTE.with(|n| *n.borrow_mut() = Some(p.clone()));
    let _ = crate::avatar::get(p.author); // start fetching their picture
    let ov = with_ui(|u| {
        u.overlay_lines.clear();
        u.overlay
    });
    unsafe {
        update_overlay();
        if let Some(ov) = ov {
            SetTimer(ov, OVERLAY_NOTE_TIMER, OVERLAY_NOTE_MS, None);
        }
    }
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.borrow_mut().as_mut().map(f))
}

pub(crate) fn sc(dpi: i32, v: i32) -> i32 {
    v * dpi / 96
}

pub fn key_down(vk: u32) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn key_name(vk: u32) -> String {
    match vk {
        0 => return "not set".into(),
        4 => return "Mouse 3".into(),
        5 => return "Mouse 4".into(),
        6 => return "Mouse 5".into(),
        _ => {}
    }
    unsafe {
        let mut scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) as i32;
        // Extended keys (arrows, Insert/Delete, right Ctrl/Alt...) need bit 24.
        if matches!(vk, 0x21..=0x2E | 0xA3 | 0xA5 | 0x5B | 0x5C | 0x6F | 0x90) {
            scan |= 0x100;
        }
        let mut buf = [0u16; 64];
        let n = GetKeyNameTextW(scan << 16, buf.as_mut_ptr(), 64);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            format!("Key {vk}")
        }
    }
}

pub(crate) unsafe fn set_text(h: HWND, s: &str) {
    let w = wide(s);
    SetWindowTextW(h, w.as_ptr());
}

unsafe fn get_text(h: HWND) -> String {
    let n = GetWindowTextLengthW(h);
    let mut buf = vec![0u16; n as usize + 1];
    let got = GetWindowTextW(h, buf.as_mut_ptr(), n + 1);
    String::from_utf16_lossy(&buf[..got.max(0) as usize])
}

pub(crate) unsafe fn make_font(dpi: i32, pt: i32, weight: i32) -> HFONT {
    make_font_q(dpi, pt, weight, CLEARTYPE_QUALITY as u32)
}

/// `make_font` with a chosen smoothing (the painter needs grayscale
/// ANTIALIASED_QUALITY: ClearType's coloured edges can't be tinted).
pub(crate) unsafe fn make_font_q(dpi: i32, pt: i32, weight: i32, quality: u32) -> HFONT {
    let face = wide("Segoe UI");
    CreateFontW(
        -(pt * dpi / 72),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        quality,
        (DEFAULT_PITCH | FF_DONTCARE) as u32,
        face.as_ptr(),
    )
}

pub fn run() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        let dpi = GetDpiForSystem() as i32;
        let hinst = GetModuleHandleW(null());

        let main_cls = wide("tinycord_main");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(main_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: app_icon(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
            lpszMenuName: null(),
            lpszClassName: main_cls.as_ptr(),
        };
        RegisterClassW(&wc);

        let ov_cls = wide("tinycord_overlay");
        let wc2 = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(overlay_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: ov_cls.as_ptr(),
        };
        RegisterClassW(&wc2);

        let sl_cls = wide("tinycord_slider");
        let wc3 = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(slider_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: sl_cls.as_ptr(),
        };
        RegisterClassW(&wc3);

        let uvol_cls = wide("tinycord_uvol");
        let wc_uvol = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(uvol_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: uvol_cls.as_ptr(),
        };
        RegisterClassW(&wc_uvol);

        let view_cls = wide("tinycord_view");
        let wc4 = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(view_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: app_icon(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: view_cls.as_ptr(),
        };
        RegisterClassW(&wc4);
        if let Ok(mut f) = crate::video::ON_FRAME.write() {
            *f = Some(view_repaint);
        }
        crate::ui_live::register(hinst);
        crate::ui_chat::register(hinst);

        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd: null_mut(),
                overlay: null_mut(),
                c: [null_mut(); 28],
                font: make_font(dpi, 9, FW_NORMAL as i32),
                bold: make_font(dpi, 9, FW_BOLD as i32),
                ofont: make_font_q(dpi, 11, FW_SEMIBOLD as i32, ANTIALIASED_QUALITY as u32),
                tagfont: make_font_q(dpi, 7, FW_BOLD as i32, ANTIALIASED_QUALITY as u32),
                vfont: make_font_q(dpi, 9, FW_SEMIBOLD as i32, ANTIALIASED_QUALITY as u32),
                dpi,
                rows: Vec::new(),
                guild_cache: Vec::new(),
                status_cache: String::new(),
                pics_seen: 0,
                overlay_lines: Vec::new(),
                restarting: false,
                logged_in_shown: None,
                keep_on_top: false,
                dev_cache: (Vec::new(), Vec::new()),
            })
        });

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut r = RECT { left: 0, top: 0, right: sc(dpi, 280), bottom: sc(dpi, 628) };
        AdjustWindowRect(&mut r, style, 0);
        let title = wide("tinycord");
        let hwnd = CreateWindowExW(
            0,
            main_cls.as_ptr(),
            title.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            r.right - r.left,
            r.bottom - r.top,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );

        let overlay = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            ov_cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        // Per-pixel alpha: drawn with UpdateLayeredWindow (see update_overlay).
        with_ui(|u| u.overlay = overlay);

        if state().keep_on_top {
            with_ui(|u| u.keep_on_top = true);
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
        set_icons(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TIMER_REFRESH, 50, None);
        SetTimer(hwnd, TIMER_TOPMOST, 2000, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let lw = crate::ui_live::hwnd();
            if !lw.is_null() && IsDialogMessageW(lw, &msg) != 0 {
                continue;
            }
            let cw = crate::ui_chat::hwnd();
            if !cw.is_null() && IsDialogMessageW(cw, &msg) != 0 {
                continue;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

pub(crate) unsafe fn child(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    dpi: i32,
    font: HFONT,
) -> HWND {
    let cls = wide(class);
    let t = wide(text);
    let ex = if class == "EDIT" || class == "LISTBOX" { WS_EX_CLIENTEDGE } else { 0 };
    let h = CreateWindowExW(
        ex,
        cls.as_ptr(),
        t.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        sc(dpi, x),
        sc(dpi, y),
        sc(dpi, w),
        sc(dpi, h),
        parent,
        id as usize as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    SendMessageW(h, WM_SETFONT, font as usize, 1);
    h
}

pub(crate) unsafe fn combo_add(h: HWND, items: &[&str]) {
    for it in items {
        let w = wide(it);
        SendMessageW(h, CB_ADDSTRING, 0, w.as_ptr() as isize);
    }
}

unsafe fn create_controls(hwnd: HWND) {
    let (dpi, font) = with_ui(|u| (u.dpi, u.font)).unwrap();
    let ts = WS_TABSTOP;
    let b = |text: &str, style: i32, x, y, w, h, id| {
        child(hwnd, "BUTTON", text, ts | style as u32, x, y, w, h, id, dpi, font)
    };
    let cbo = |x, y, w, id| {
        child(hwnd, "COMBOBOX", "", ts | WS_VSCROLL | CBS_DROPDOWNLIST as u32, x, y, w, 300, id, dpi, font)
    };
    let mut c = [null_mut(); 28];
    c[0] = child(hwnd, "STATIC", "Starting...", SS_LEFT as u32 | SS_ENDELLIPSIS as u32, 6, 6, 268, 18, ID_STATUS, dpi, font);
    c[1] = child(hwnd, "EDIT", "", ts | ES_PASSWORD as u32 | ES_AUTOHSCROLL as u32, 6, 28, 190, 24, ID_TOKEN, dpi, font);
    c[2] = b("Log in", BS_PUSHBUTTON, 202, 28, 72, 24, ID_LOGIN);
    // Servers, with their icons (drawn by us).
    c[3] = child(
        hwnd,
        "COMBOBOX",
        "",
        ts | WS_VSCROLL | (CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32,
        6,
        28,
        120,
        300,
        ID_GUILD,
        dpi,
        font,
    );
    // Our Discord status (Online / Idle / DND / Invisible).
    c[26] = cbo(130, 28, 66, ID_PRESENCE);
    c[21] = b("Log out", BS_PUSHBUTTON, 202, 28, 72, 24, ID_LOGOUT);
    c[4] = child(
        hwnd,
        "LISTBOX",
        "",
        ts | WS_VSCROLL | (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT) as u32,
        6,
        58,
        268,
        200,
        ID_LIST,
        dpi,
        font,
    );
    c[5] = b("Join", BS_PUSHBUTTON, 6, 264, 64, 26, ID_JOIN);
    c[6] = b("Mute", BS_AUTOCHECKBOX | BS_PUSHLIKE, 74, 264, 64, 26, ID_MUTE);
    c[7] = b("Deafen", BS_AUTOCHECKBOX | BS_PUSHLIKE, 142, 264, 64, 26, ID_DEAF);
    c[20] = b("Go Live", BS_PUSHBUTTON, 210, 264, 64, 26, ID_LIVE);
    // Section headings: a small bold title and a thin line after it.
    let bold = with_ui(|u| u.bold).unwrap_or(font);
    let heading = |title: &str, y: i32| {
        let w = 6 + title.chars().count() as i32 * 7;
        child(hwnd, "STATIC", title, SS_LEFT as u32, 6, y, w, 16, 0, dpi, bold);
        // SS_ETCHEDHORZ (0x10): a thin sunken line.
        child(hwnd, "STATIC", "", 0x10, w + 8, y + 8, 268 - w - 2, 2, 0, dpi, font);
    };

    heading("VOICE & MIC", 298);
    c[8] = cbo(6, 318, 130, ID_MODE);
    c[9] = b("PTT key: not set", BS_PUSHBUTTON, 142, 317, 132, 25, ID_KEY);
    c[10] = child(hwnd, "tinycord_slider", "", 0, 6, 348, 268, 22, ID_SENS, dpi, font);
    c[18] = child(hwnd, "tinycord_slider", "", 0, 6, 374, 268, 22, ID_VOL, dpi, font);
    c[19] = child(hwnd, "tinycord_slider", "", 0, 6, 400, 268, 22, ID_NSLVL, dpi, font);
    c[27] = b("AI noise removal (like Krisp)", BS_AUTOCHECKBOX, 8, 426, 264, 22, ID_AINS);
    c[14] = b("Clarity boost", BS_AUTOCHECKBOX, 8, 450, 128, 22, ID_NS);
    c[15] = b("Auto gain", BS_AUTOCHECKBOX, 144, 450, 128, 22, ID_AGC);
    c[16] = cbo(6, 476, 132, ID_MIC);
    c[17] = cbo(142, 476, 132, ID_SPKDEV);

    heading("OVERLAY", 508);
    c[11] = cbo(6, 528, 132, ID_OVERLAY);
    c[12] = b("Speakers only", BS_AUTOCHECKBOX, 146, 528, 126, 22, ID_SPK);
    c[24] = child(hwnd, "tinycord_slider", "", 0, 6, 556, 200, 22, ID_OVCLEAR, dpi, font);
    c[25] = b("Move", BS_PUSHBUTTON, 210, 555, 64, 24, ID_OVMOVE);

    // Bottom row.
    child(hwnd, "STATIC", "", 0x10, 6, 588, 268, 2, 0, dpi, font);
    c[13] = b("Keep on top", BS_AUTOCHECKBOX, 8, 598, 128, 22, ID_TOP);
    c[22] = b("Chat", BS_PUSHBUTTON, 142, 596, 64, 24, ID_CHAT);
    c[23] = b("Update", BS_PUSHBUTTON, 210, 596, 64, 24, ID_UPDATE);
    SendMessageW(c[16], CB_SETDROPPEDWIDTH, sc(dpi, 320) as usize, 0);
    SendMessageW(c[17], CB_SETDROPPEDWIDTH, sc(dpi, 320) as usize, 0);

    combo_add(c[8], &["Voice activation", "Push-to-talk", "Open mic"]);
    combo_add(c[11], &OVERLAY_NAMES);
    combo_add(c[26], &state::STATUSES.map(|(_, label)| label));
    SendMessageW(c[26], CB_SETDROPPEDWIDTH, sc(dpi, 90) as usize, 0);

    let s = state();
    let mode_idx = match s.mode {
        MicMode::Voice => 0,
        MicMode::Ptt => 1,
        MicMode::Open => 2,
    };
    SendMessageW(c[8], CB_SETCURSEL, mode_idx, 0);
    SendMessageW(c[11], CB_SETCURSEL, s.overlay as usize, 0);
    let presence = state::STATUSES.iter().position(|(k, _)| *k == s.presence).unwrap_or(0);
    SendMessageW(c[26], CB_SETCURSEL, presence, 0);
    SendMessageW(c[12], BM_SETCHECK, s.overlay_speakers_only as usize, 0);
    SendMessageW(c[13], BM_SETCHECK, s.keep_on_top as usize, 0);
    drop(s);
    let sh = crate::voice::shared();
    SendMessageW(c[14], BM_SETCHECK, sh.clarity.load(Ordering::Relaxed) as usize, 0);
    SendMessageW(c[15], BM_SETCHECK, sh.auto_gain.load(Ordering::Relaxed) as usize, 0);
    SendMessageW(c[27], BM_SETCHECK, sh.ai_ns.load(Ordering::Relaxed) as usize, 0);

    with_ui(|u| {
        u.hwnd = hwnd;
        u.c = c;
    });
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            0
        }
        WM_TIMER => {
            if wp == TIMER_REFRESH {
                capture_key();
                mic_meter(hwnd);
                let live = { let s = state(); s.joined.is_some() && s.voice_ready };
                if let Some(sl) = with_ui(|u| u.c[10]) {
                    if live {
                        InvalidateRect(sl, null(), 0);
                    }
                }
                if state::DIRTY.swap(false, Ordering::AcqRel) {
                    refresh();
                }
            } else if wp == TIMER_TOPMOST {
                if let Some(ov) = with_ui(|u| u.overlay) {
                    if IsWindowVisible(ov) != 0 {
                        SetWindowPos(ov, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    }
                }
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            on_command(id, code);
            0
        }
        WM_CONTEXTMENU => {
            if with_ui(|u| u.c[4]) == Some(wp as HWND) {
                volume_menu(hwnd, lp);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_MEASUREITEM => {
            let mi = lp as *mut MEASUREITEMSTRUCT;
            let dpi = with_ui(|u| u.dpi).unwrap_or(96);
            (*mi).itemHeight = sc(dpi, 20) as u32;
            1
        }
        WM_DRAWITEM => {
            draw_item(&*(lp as *const DRAWITEMSTRUCT));
            1
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        crate::ui_chat::WM_TRAY => {
            crate::ui_chat::on_tray(lp);
            0
        }
        WM_DESTROY => {
            crate::ui_chat::remove_tray();
            store::save_settings();
            if state().joined.is_some() {
                state::send(Cmd::Leave);
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Right-click on someone in the list: a small slider for how loud they are
/// for you.
unsafe fn volume_menu(hwnd: HWND, lp: LPARAM) {
    let Some((lb, rows)) = with_ui(|u| (u.c[4], u.rows.clone())) else { return };
    let mut pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
    let idx = if lp == -1 {
        // From the keyboard (menu key): use the selected row.
        let i = SendMessageW(lb, LB_GETCURSEL, 0, 0);
        let mut rc: RECT = std::mem::zeroed();
        SendMessageW(lb, LB_GETITEMRECT, i.max(0) as usize, &mut rc as *mut RECT as isize);
        pt = POINT { x: rc.left + 20, y: rc.bottom };
        ClientToScreen(lb, &mut pt);
        i
    } else {
        let mut cp = pt;
        ScreenToClient(lb, &mut cp);
        let r = SendMessageW(lb, LB_ITEMFROMPOINT, 0, ((cp.y as u16 as isize) << 16) | cp.x as u16 as isize);
        if (r >> 16) & 0xFFFF != 0 {
            return; // not on a row
        }
        let i = r & 0xFFFF;
        SendMessageW(lb, LB_SETCURSEL, i as usize, 0);
        i
    };
    let Some(row) = rows.get(idx.max(0) as usize).filter(|_| idx >= 0).cloned() else { return };
    let (me, guild) = { let s = state(); (s.me, s.selected_guild) };
    if row.kind != RowKind::Member || row.id == me {
        return;
    }
    let name = state().name_of(guild, row.id);
    open_user_volume(hwnd, row.id, name, pt);
}

// ---------------------------------------------------------------------------
// Per-friend volume popup: "Volume for X", a 0-200% slider, closes when you
// click elsewhere or press Esc / Enter.
// ---------------------------------------------------------------------------

thread_local! {
    /// The friend the open volume popup is for: (user id, name).
    static UVOL: RefCell<Option<(u64, String)>> = const { RefCell::new(None) };
}

/// Bar position inside the popup: (left, right, top, bottom).
fn uvol_bar(dpi: i32, w: i32) -> (i32, i32, i32, i32) {
    let top = sc(dpi, 36);
    (sc(dpi, 12), w - sc(dpi, 56), top, top + sc(dpi, 8))
}

unsafe fn open_user_volume(owner: HWND, uid: u64, name: String, pt: POINT) {
    let dpi = with_ui(|u| u.dpi).unwrap_or(96);
    UVOL.with(|u| *u.borrow_mut() = Some((uid, name)));
    let (w, h) = (sc(dpi, 280), sc(dpi, 60));
    let x = pt.x.min(GetSystemMetrics(SM_CXSCREEN) - w).max(0);
    let y = pt.y.min(GetSystemMetrics(SM_CYSCREEN) - h).max(0);
    let cls = wide("tinycord_uvol");
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        cls.as_ptr(),
        null(),
        WS_POPUP | WS_BORDER,
        x,
        y,
        w,
        h,
        owner,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if hwnd.is_null() {
        return;
    }
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    SetFocus(hwnd);
}

unsafe fn uvol_set(hwnd: HWND, pct: i32) {
    let Some(uid) = UVOL.with(|u| u.borrow().as_ref().map(|x| x.0)) else { return };
    let mut v = pct.clamp(0, crate::voice::USER_VOL_MAX as i32);
    if (v - 100).abs() <= 4 {
        v = 100; // easy to land back on 100%
    }
    crate::voice::set_user_volume(uid, v as u16);
    InvalidateRect(hwnd, null(), 0);
}

unsafe fn uvol_set_from_x(hwnd: HWND, x: i32) {
    let dpi = with_ui(|u| u.dpi).unwrap_or(96);
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    let (l, r, _, _) = uvol_bar(dpi, rc.right);
    let frac = ((x - l) as f32 / (r - l).max(1) as f32).clamp(0.0, 1.0);
    uvol_set(hwnd, (frac * crate::voice::USER_VOL_MAX as f32).round() as i32);
}

unsafe extern "system" fn uvol_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let x_of = |lp: LPARAM| (lp & 0xFFFF) as u16 as i16 as i32;
    let cur = || UVOL.with(|u| u.borrow().as_ref().map(|x| crate::voice::user_volume(x.0) as i32)).unwrap_or(100);
    match msg {
        WM_ERASEBKGND => 1,
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            uvol_set_from_x(hwnd, x_of(lp));
            0
        }
        WM_MOUSEMOVE => {
            if GetCapture() == hwnd {
                uvol_set_from_x(hwnd, x_of(lp));
            }
            0
        }
        WM_LBUTTONUP => {
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as u16 as i16 as i32;
            uvol_set(hwnd, cur() + if delta > 0 { 5 } else { -5 });
            0
        }
        WM_KEYDOWN => {
            match wp as u16 {
                VK_LEFT | VK_DOWN => uvol_set(hwnd, cur() - 5),
                VK_RIGHT | VK_UP => uvol_set(hwnd, cur() + 5),
                VK_ESCAPE | VK_RETURN => {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
                _ => {}
            }
            0
        }
        WM_ACTIVATE => {
            if (wp & 0xFFFF) as u32 == WA_INACTIVE {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            0
        }
        WM_DESTROY => {
            if let Some((uid, name)) = UVOL.with(|u| u.borrow_mut().take()) {
                let v = crate::voice::user_volume(uid);
                store::save_settings();
                state::set_status(if v == 0 { format!("{name} silenced (only for you)") } else { format!("{name}: {v}%") });
                state::changed();
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let mem = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
            let old_bmp = SelectObject(mem, bmp as _);
            let bg = CreateSolidBrush(rgb(255, 255, 255));
            FillRect(mem, &rc, bg);
            DeleteObject(bg as _);
            let (dpi, font, bold) = with_ui(|u| (u.dpi, u.font, u.bold)).unwrap_or((96, null_mut(), null_mut()));
            SetBkMode(mem, TRANSPARENT as i32);
            let name = UVOL.with(|u| u.borrow().as_ref().map(|x| x.1.clone())).unwrap_or_default();
            let v = cur();

            // Title
            SelectObject(mem, bold as _);
            SetTextColor(mem, rgb(30, 30, 30));
            let mut tr = RECT { left: sc(dpi, 12), top: sc(dpi, 6), right: rc.right - sc(dpi, 8), bottom: sc(dpi, 28) };
            let t = wide(&format!("Volume for {name}"));
            DrawTextW(mem, t.as_ptr(), -1, &mut tr, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);

            // Bar: grey track, blue up to the value, tick at 100%.
            let (l, r, top, bottom) = uvol_bar(dpi, rc.right);
            let fill = |x0: i32, x1: i32, y0: i32, y1: i32, color: COLORREF| {
                let b = CreateSolidBrush(color);
                FillRect(mem, &RECT { left: x0, top: y0, right: x1.max(x0), bottom: y1 }, b);
                DeleteObject(b as _);
            };
            let max = crate::voice::USER_VOL_MAX as f32;
            let at = |p: f32| l + ((r - l) as f32 * (p / max).clamp(0.0, 1.0)) as i32;
            fill(l, r, top, bottom, rgb(215, 215, 220));
            fill(l, at(v as f32), top, bottom, if v == 0 { rgb(160, 160, 165) } else { rgb(88, 101, 242) });
            let mid = at(100.0);
            fill(mid, mid + 1, top - sc(dpi, 3), bottom + sc(dpi, 3), rgb(150, 150, 158));
            // Round handle
            let hx = at(v as f32);
            let hr = sc(dpi, 7);
            let cy = (top + bottom) / 2;
            let hb = CreateSolidBrush(rgb(255, 255, 255));
            let pen = CreatePen(PS_SOLID, 1, rgb(150, 150, 158));
            let ob = SelectObject(mem, hb as _);
            let op = SelectObject(mem, pen as _);
            Ellipse(mem, hx - hr, cy - hr, hx + hr + 1, cy + hr + 1);
            SelectObject(mem, ob);
            SelectObject(mem, op);
            DeleteObject(hb as _);
            DeleteObject(pen as _);

            // Value
            SelectObject(mem, font as _);
            SetTextColor(mem, rgb(60, 60, 66));
            let mut vr = RECT { left: r + sc(dpi, 12), top: top - sc(dpi, 10), right: rc.right - sc(dpi, 4), bottom: bottom + sc(dpi, 10) };
            let t = wide(&if v == 0 { "off".to_string() } else { format!("{v}%") });
            DrawTextW(mem, t.as_ptr(), -1, &mut vr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

            BitBlt(hdc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, old_bmp);
            DeleteObject(bmp as _);
            DeleteDC(mem);
            EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn on_command(id: i32, code: u32) {
    let Some(c) = with_ui(|u| u.c) else { return };
    match (id, code) {
        (ID_LOGIN, BN_CLICKED) => {
            let t = get_text(c[1]);
            set_text(c[1], "");
            state::set_status("Logging in...");
            state::send(Cmd::Login(t));
        }
        (ID_GUILD, CBN_SELCHANGE) => {
            let i = SendMessageW(c[3], CB_GETCURSEL, 0, 0);
            let gid = with_ui(|u| u.guild_cache.get(i as usize).map(|g| g.0)).flatten();
            if let Some(g) = gid {
                state().selected_guild = g;
                state::send(Cmd::ViewGuild(g));
                state::changed();
            }
        }
        (ID_LIST, LBN_DBLCLK) => join_selected(),
        (ID_LIST, LBN_SELCHANGE) => state::changed(),
        (ID_JOIN, BN_CLICKED) => {
            if selected_live() {
                join_selected();
            } else if state().joined.is_some() {
                state::send(Cmd::Leave);
            } else {
                join_selected();
            }
        }
        // Opens the Go Live window, also while live: change the stream's
        // settings or stop it there (closing that window doesn't lock you out).
        (ID_LIVE, BN_CLICKED) => crate::ui_live::open(),
        (ID_MUTE, BN_CLICKED) => {
            state().muted = SendMessageW(c[6], BM_GETCHECK, 0, 0) == 1;
            state::send(Cmd::UpdateSelf);
        }
        (ID_DEAF, BN_CLICKED) => {
            state().deafened = SendMessageW(c[7], BM_GETCHECK, 0, 0) == 1;
            state::send(Cmd::UpdateSelf);
        }
        (ID_MODE, CBN_SELCHANGE) => {
            let i = SendMessageW(c[8], CB_GETCURSEL, 0, 0);
            state().mode = match i {
                1 => MicMode::Ptt,
                2 => MicMode::Open,
                _ => MicMode::Voice,
            };
            store::save_settings();
            state::changed();
        }
        (ID_KEY, BN_CLICKED) => {
            state().capturing_key = true;
            set_text(c[9], "Press a key... (Esc)");
        }
        (ID_OVERLAY, CBN_SELCHANGE) => {
            let i = SendMessageW(c[11], CB_GETCURSEL, 0, 0);
            state().overlay = i.clamp(0, state::OVERLAY_MAX as isize) as u8;
            store::save_settings();
            with_ui(|u| u.overlay_lines.clear());
            state::changed();
        }
        (ID_SPK, BN_CLICKED) => {
            state().overlay_speakers_only = SendMessageW(c[12], BM_GETCHECK, 0, 0) == 1;
            store::save_settings();
            state::changed();
        }
        (ID_NS, BN_CLICKED) => {
            let on = SendMessageW(c[14], BM_GETCHECK, 0, 0) == 1;
            crate::voice::shared().clarity.store(on, Ordering::Relaxed);
            store::save_settings();
        }
        (ID_AGC, BN_CLICKED) => {
            let on = SendMessageW(c[15], BM_GETCHECK, 0, 0) == 1;
            crate::voice::shared().auto_gain.store(on, Ordering::Relaxed);
            store::save_settings();
        }
        (ID_MIC | ID_SPKDEV, CBN_DROPDOWN) => crate::refresh_devices(),
        (ID_MIC, CBN_SELCHANGE) => {
            let i = SendMessageW(c[16], CB_GETCURSEL, 0, 0);
            let name = if i <= 0 { None } else { state().input_devices.get(i as usize - 1).cloned() };
            let krisp = name.as_deref().is_some_and(|n| n.to_lowercase().contains("krisp"));
            {
                let mut s = state();
                s.mic_device = name;
                s.mic_chosen = true;
            }
            if krisp {
                // Krisp already cleans the audio; doing it twice sounds worse.
                crate::voice::shared().noise_suppression.store(false, Ordering::Relaxed);
                InvalidateRect(c[19], null(), 0);
            }
            store::save_settings();
            state::send(Cmd::RestartAudio);
        }
        (ID_SPKDEV, CBN_SELCHANGE) => {
            let i = SendMessageW(c[17], CB_GETCURSEL, 0, 0);
            let name = if i <= 0 { None } else { state().output_devices.get(i as usize - 1).cloned() };
            state().spk_device = name;
            store::save_settings();
            state::send(Cmd::RestartAudio);
        }
        (ID_CHAT, BN_CLICKED) => crate::ui_chat::open(None),
        (ID_OVMOVE, BN_CLICKED) => toggle_overlay_move(),
        (ID_AINS, BN_CLICKED) => {
            let on = SendMessageW(c[27], BM_GETCHECK, 0, 0) == 1;
            crate::voice::shared().ai_ns.store(on, Ordering::Relaxed);
            store::save_settings();
            state::set_status(if on {
                "AI noise removal: starting (first time downloads 8 MB)"
            } else {
                "AI noise removal off (memory freed)"
            });
        }
        (ID_PRESENCE, CBN_SELCHANGE) => {
            let i = SendMessageW(c[26], CB_GETCURSEL, 0, 0).clamp(0, 3) as usize;
            let (key, label) = state::STATUSES[i];
            state().presence = key;
            store::save_settings();
            state::send(Cmd::SetStatus(key));
            state::set_status(format!("Status: {label}"));
        }
        (ID_UPDATE, BN_CLICKED) => {
            use crate::update::{self, Update};
            match update::status() {
                Update::Available { version, .. } => {
                    let Some(h) = with_ui(|u| u.hwnd) else { return };
                    let text = wide(&format!(
                        "Install tinycord {version} now?\n\ntinycord will restart. If you're in a voice channel, join it again after."
                    ));
                    let title = wide("tinycord update");
                    if MessageBoxW(h, text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES {
                        state::set_status(format!("Downloading tinycord {version}..."));
                        update::install();
                    }
                }
                Update::Ready(exe) => restart_into(&exe),
                Update::Checking | Update::Downloading(_) => {}
                _ => {
                    state::set_status("Checking for updates...");
                    update::check(false);
                }
            }
        }
        (ID_LOGOUT, BN_CLICKED) => {
            let Some(h) = with_ui(|u| u.hwnd) else { return };
            let text = wide("Log out of this Discord account?\n\nYou'll need to paste a token to log in again.");
            let title = wide("tinycord");
            if MessageBoxW(h, text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES {
                state::set_status("Logging out...");
                state::send(Cmd::Logout);
            }
        }
        (ID_TOP, BN_CLICKED) => {
            let on = SendMessageW(c[13], BM_GETCHECK, 0, 0) == 1;
            state().keep_on_top = on;
            store::save_settings();
            if let Some(h) = with_ui(|u| {
                u.keep_on_top = on;
                u.hwnd
            }) {
                let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
                SetWindowPos(h, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
        }
        _ => {}
    }
}

/// Shows the mic level in the title bar while in voice (about 4 times a second).
unsafe fn mic_meter(hwnd: HWND) {
    use std::sync::atomic::AtomicU32;
    static TICK: AtomicU32 = AtomicU32::new(0);
    if TICK.fetch_add(1, Ordering::Relaxed) % 5 != 0 {
        return;
    }
    let (in_voice, talking) = {
        let s = state();
        (s.joined.is_some() && s.voice_ready, s.self_talking)
    };
    let title = if in_voice {
        let db = f32::from_bits(crate::voice::shared().mic_level.load(Ordering::Relaxed));
        let bars = (((db + 60.0) / 6.0).clamp(0.0, 10.0)) as usize;
        let sh = crate::voice::shared();
        let gain = f32::from_bits(sh.agc_gain.load(Ordering::Relaxed));
        let clip = sh.last_clip_ms.load(Ordering::Relaxed);
        let clipping = clip != 0 && sh.now_ms().saturating_sub(clip) < 2000;
        format!(
            "tinycord  mic {}{} {:.0} dB  x{:.1}{}",
            "\u{2588}".repeat(bars),
            "\u{2591}".repeat(10 - bars),
            db.max(-99.0),
            gain,
            if talking { "  SENDING" } else { "" }
        ) + if clipping { "  MIC CLIPPING - lower Windows mic level" } else { "" }
    } else {
        "tinycord".to_string()
    };
    set_text(hwnd, &title);
}

/// Is the selected row someone else who is streaming?
unsafe fn selected_live() -> bool {
    let Some((lb, rows)) = with_ui(|u| (u.c[4], u.rows.clone())) else { return false };
    let i = SendMessageW(lb, LB_GETCURSEL, 0, 0);
    let me = state().me;
    i >= 0
        && rows
            .get(i as usize)
            .is_some_and(|r| r.kind == RowKind::Member && r.live && r.id != me)
}

unsafe fn join_selected() {
    let Some((lb, rows)) = with_ui(|u| (u.c[4], u.rows.clone())) else { return };
    let i = SendMessageW(lb, LB_GETCURSEL, 0, 0);
    if i < 0 {
        return;
    }
    let Some(row) = rows.get(i as usize) else { return };
    let g = state().selected_guild;
    if g != 0 && row.channel != 0 {
        if row.kind == RowKind::Member && row.live && row.id != state().me {
            state::send(Cmd::Watch(g, row.channel, row.id));
        } else {
            state::send(Cmd::Join(g, row.channel));
        }
    }
}

/// While "Press a key..." is active, take the first key or mouse button
/// pressed (left/right click are skipped so the click on the button itself
/// doesn't count).
unsafe fn capture_key() {
    if !state().capturing_key {
        return;
    }
    if key_down(VK_ESCAPE as u32) {
        state().capturing_key = false;
        state::changed();
        return;
    }
    for vk in 3u32..=254 {
        if matches!(vk, 0x10 | 0x11 | 0x12 | 0x1B) {
            continue; // generic Shift/Ctrl/Alt (we use the left/right ones), Esc
        }
        if key_down(vk) {
            let mut s = state();
            s.ptt_key = vk;
            s.capturing_key = false;
            if s.mode != MicMode::Ptt {
                s.mode = MicMode::Ptt;
            }
            drop(s);
            store::save_settings();
            if let Some(c) = with_ui(|u| u.c) {
                SendMessageW(c[8], CB_SETCURSEL, 1, 0);
            }
            state::changed();
            return;
        }
    }
}

fn build_rows() -> Vec<Row> {
    let s = state();
    let g = s.selected_guild;
    let Some(guild) = s.guilds.iter().find(|x| x.id == g) else { return Vec::new() };
    let mut rows = Vec::new();
    for ch in &guild.voice {
        let here = s.joined == Some((g, ch.id));
        rows.push(Row {
            kind: RowKind::Chan,
            id: ch.id,
            channel: ch.id,
            text: ch.name.clone(),
            talking: false,
            dim: false,
            here,
            live: false,
            viewer: false,
            voice_icon: 0,
        });
        for (uid, name, vs) in s.members_of(g, ch.id) {
            let mut text = name;
            let me = uid == s.me;
            if me {
                if let Some(l) = &s.live {
                    text.push_str(&format!("  ({} watching)", l.viewers.len()));
                }
            } else {
                match crate::voice::user_volume(uid) {
                    0 => text.push_str("  (silenced)"),
                    100 => {}
                    v => text.push_str(&format!("  ({v}%)")),
                }
            }
            rows.push(Row {
                kind: RowKind::Member,
                id: uid,
                channel: ch.id,
                text,
                talking: s.is_speaking(uid),
                dim: vs.mute || vs.deaf,
                here,
                live: vs.streaming || (me && s.live.is_some()),
                viewer: s.live.as_ref().is_some_and(|l| l.viewers.contains(&uid)),
                voice_icon: if vs.deaf { 2 } else if vs.mute { 1 } else { 0 },
            });
        }
    }
    rows
}

unsafe fn refresh() {
    let rows = build_rows();
    let s = state();
    let status = s.status.clone();
    let logged_in = s.logged_in;
    let guilds: Vec<(u64, String)> = s.guilds.iter().map(|g| (g.id, g.name.clone())).collect();
    let mut selected = s.selected_guild;
    let joined = s.joined.is_some();
    let (muted, deaf) = (s.muted, s.deafened);
    let key_txt = if s.capturing_key {
        "Press a key... (Esc)".to_string()
    } else {
        format!("PTT key: {}", key_name(s.ptt_key))
    };
    let mode = s.mode;
    let live = s.live.is_some();
    drop(s);

    // Pick a server automatically the first time.
    if logged_in && !guilds.iter().any(|g| g.0 == selected) {
        if let Some(first) = guilds.first() {
            selected = first.0;
            state().selected_guild = selected;
            state::send(Cmd::ViewGuild(selected));
            state::DIRTY.store(true, Ordering::Release);
        }
    }

    let Some((c, cached_guilds, cached_status, shown_login)) =
        with_ui(|u| (u.c, u.guild_cache.clone(), u.status_cache.clone(), u.logged_in_shown))
    else {
        return;
    };

    if status != cached_status {
        set_text(c[0], &status);
        with_ui(|u| u.status_cache = status);
    }
    if shown_login != Some(logged_in) {
        let (a, b) = if logged_in { (SW_HIDE, SW_SHOW) } else { (SW_SHOW, SW_HIDE) };
        ShowWindow(c[1], a);
        ShowWindow(c[2], a);
        ShowWindow(c[3], b);
        ShowWindow(c[26], b);
        ShowWindow(c[21], b);
        with_ui(|u| u.logged_in_shown = Some(logged_in));
    }
    // New pictures arrived: repaint the lists that show them.
    let gen = crate::avatar::generation();
    if with_ui(|u| std::mem::replace(&mut u.pics_seen, gen) != gen).unwrap_or(false) {
        InvalidateRect(c[3], null(), 0);
        crate::ui_chat::repaint_lists();
    }
    if guilds != cached_guilds {
        SendMessageW(c[3], CB_RESETCONTENT, 0, 0);
        for (_, name) in &guilds {
            let w = wide(name);
            SendMessageW(c[3], CB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        with_ui(|u| u.guild_cache = guilds.clone());
    }
    if let Some(i) = guilds.iter().position(|g| g.0 == selected) {
        if SendMessageW(c[3], CB_GETCURSEL, 0, 0) != i as isize {
            SendMessageW(c[3], CB_SETCURSEL, i, 0);
        }
    }

    // Channel list: rebuild only when the text/order changed, otherwise just repaint.
    let old = with_ui(|u| std::mem::replace(&mut u.rows, rows.clone())).unwrap_or_default();
    let same_shape = old.len() == rows.len()
        && old.iter().zip(rows.iter()).all(|(a, b)| a.id == b.id && a.text == b.text && a.kind == b.kind);
    let lb = c[4];
    if !same_shape {
        let top = SendMessageW(lb, LB_GETTOPINDEX, 0, 0);
        let sel = SendMessageW(lb, LB_GETCURSEL, 0, 0);
        let sel_key = old.get(sel.max(0) as usize).filter(|_| sel >= 0).map(|r| (r.id, r.kind.clone()));
        SendMessageW(lb, WM_SETREDRAW, 0, 0);
        SendMessageW(lb, LB_RESETCONTENT, 0, 0);
        for r in &rows {
            let w = wide(&r.text);
            SendMessageW(lb, LB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        if let Some((id, kind)) = sel_key {
            if let Some(i) = rows.iter().position(|r| r.id == id && r.kind == kind) {
                SendMessageW(lb, LB_SETCURSEL, i, 0);
            }
        }
        SendMessageW(lb, LB_SETTOPINDEX, top.max(0) as usize, 0);
        SendMessageW(lb, WM_SETREDRAW, 1, 0);
        InvalidateRect(lb, null(), 1);
    } else if old != rows {
        InvalidateRect(lb, null(), 0);
    }

    set_text(c[5], if selected_live() { "Watch" } else if joined { "Leave" } else { "Join" });
    SendMessageW(c[6], BM_SETCHECK, muted as usize, 0);
    SendMessageW(c[7], BM_SETCHECK, deaf as usize, 0);
    set_text(c[20], if live { "Live..." } else { "Go Live" });
    let pings = state().pings.len();
    set_text(c[22], &if pings > 0 { format!("Chat ({pings} @)") } else { "Chat".to_string() });
    set_text(c[9], &key_txt);
    update_button(&c);
    EnableWindow(c[9], (mode == MicMode::Ptt || key_txt.starts_with("Press")) as i32);

    update_devices(&c);
    InvalidateRect(c[19], null(), 0);

    update_overlay();
    update_viewer();
    crate::ui_live::update();
    crate::ui_chat::update();
}

/// Update button text; restarts into the new exe once it's downloaded.
unsafe fn update_button(c: &[HWND; 28]) {
    use crate::update::Update;
    let st = crate::update::status();
    let label = match &st {
        Update::Checking => "Checking".to_string(),
        Update::Available { .. } => "Update!".to_string(),
        Update::Downloading(p) => format!("{p}%"),
        Update::Ready(_) => "Restart".to_string(),
        _ => "Update".to_string(),
    };
    set_text(c[23], &label);
    if let Update::Ready(exe) = st {
        if !with_ui(|u| u.restarting).unwrap_or(true) {
            restart_into(&exe);
        }
    }
}

unsafe fn restart_into(exe: &std::path::Path) {
    with_ui(|u| u.restarting = true);
    if crate::update::restart(exe) {
        if let Some(h) = with_ui(|u| u.hwnd) {
            DestroyWindow(h);
        }
    }
}

unsafe fn update_devices(c: &[HWND; 28]) {
    let (ins, outs, mic, spk) = {
        let s = state();
        (s.input_devices.clone(), s.output_devices.clone(), s.mic_device.clone(), s.spk_device.clone())
    };
    let Some(cache) = with_ui(|u| u.dev_cache.clone()) else { return };
    let fill = |h: HWND, label: &str, list: &[String]| {
        SendMessageW(h, CB_RESETCONTENT, 0, 0);
        let w = wide(label);
        SendMessageW(h, CB_ADDSTRING, 0, w.as_ptr() as isize);
        for n in list {
            let w = wide(n);
            SendMessageW(h, CB_ADDSTRING, 0, w.as_ptr() as isize);
        }
    };
    if cache.0 != ins {
        fill(c[16], "Mic: Windows default", &ins);
    }
    if cache.1 != outs {
        fill(c[17], "Speakers: Windows default", &outs);
    }
    if cache.0 != ins || cache.1 != outs {
        with_ui(|u| u.dev_cache = (ins.clone(), outs.clone()));
    }
    let pick = |list: &[String], want: &Option<String>| -> usize {
        want.as_ref().and_then(|n| list.iter().position(|x| x == n)).map(|i| i + 1).unwrap_or(0)
    };
    let mi = pick(&ins, &mic);
    let si = pick(&outs, &spk);
    if SendMessageW(c[16], CB_GETCURSEL, 0, 0) != mi as isize {
        SendMessageW(c[16], CB_SETCURSEL, mi, 0);
    }
    if SendMessageW(c[17], CB_GETCURSEL, 0, 0) != si as isize {
        SendMessageW(c[17], CB_SETCURSEL, si, 0);
    }
}

unsafe fn draw_item(di: &DRAWITEMSTRUCT) {
    if di.CtlID == ID_GUILD as u32 {
        let gid = with_ui(|u| u.guild_cache.get(di.itemID as usize).map(|g| g.0)).flatten();
        draw_pic_item(di, gid.and_then(crate::avatar::server), true);
        return;
    }
    if di.CtlID != ID_LIST as u32 || di.itemID == u32::MAX {
        return;
    }
    let Some((row, font, bold, tagfont, dpi)) =
        with_ui(|u| (u.rows.get(di.itemID as usize).cloned(), u.font, u.bold, u.tagfont, u.dpi))
    else {
        return;
    };
    let Some(row) = row else { return };
    let hdc = di.hDC;
    let mut rc = di.rcItem;
    let selected = di.itemState & ODS_SELECTED != 0;
    let bg = if selected { rgb(204, 228, 247) } else { rgb(255, 255, 255) };
    let brush = CreateSolidBrush(bg);
    FillRect(hdc, &rc, brush);
    DeleteObject(brush as _);
    SetBkMode(hdc, TRANSPARENT as i32);

    match row.kind {
        RowKind::Chan => {
            SelectObject(hdc, bold as _);
            SetTextColor(hdc, if row.here { rgb(0, 110, 200) } else { rgb(40, 40, 40) });
            rc.left += sc(dpi, 4);
            let t = wide(&format!("{} {}", if row.here { "\u{25B6}" } else { "\u{25B8}" }, row.text));
            DrawTextW(hdc, t.as_ptr(), -1, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        }
        RowKind::Member => {
            let d = sc(dpi, 8);
            let x = rc.left + sc(dpi, 18);
            {
                // Profile picture (green ring when talking), or a dot until
                // it has arrived.
                let (cw, ch) = (sc(dpi, 20), rc.bottom - rc.top);
                let bg = if selected { paint::Rgb(204, 228, 247) } else { paint::Rgb(255, 255, 255) };
                let mut cv = paint::Canvas::new(cw, ch);
                cv.fill(bg);
                let (cx, cy) = (cw as f32 / 2.0, ch as f32 / 2.0);
                let green = paint::Rgb(35, 190, 85);
                match crate::avatar::get(row.id) {
                    Some(pic) => {
                        let r = sc(dpi, 8) as f32;
                        if row.talking {
                            cv.circle(cx, cy, r + sc(dpi, 2) as f32, green, 1.0);
                            cv.circle(cx, cy, r + 0.5, bg, 1.0);
                        }
                        cv.image_circle(&pic, cx, cy, r);
                    }
                    None => {
                        let c = if row.talking { green } else { paint::Rgb(200, 200, 200) };
                        cv.circle(cx, cy, d as f32 / 2.0, c, 1.0);
                    }
                }
                cv.blit(hdc, x + d / 2 - cw / 2, rc.top);
            }
            SelectObject(hdc, if row.talking { bold } else { font } as _);
            SetTextColor(
                hdc,
                if row.talking {
                    rgb(20, 150, 60)
                } else if row.dim {
                    rgb(140, 140, 140)
                } else {
                    rgb(30, 30, 30)
                },
            );
            rc.left = x + d + sc(dpi, 8);
            // Everything on the row is centred on its middle line: badges
            // exactly, names by their capital letters.
            let cy = (rc.top + rc.bottom) as f32 / 2.0;
            let row_h = rc.bottom - rc.top;
            let bh = sc(dpi, 14);
            let bg_rgb = if selected { paint::Rgb(204, 228, 247) } else { paint::Rgb(255, 255, 255) };
            if row.live {
                // Red "LIVE" badge on the right.
                let w = live_badge_w(tagfont, dpi);
                let bx = rc.right - sc(dpi, 6) - w;
                let mut cv = paint::Canvas::new(w, row_h);
                cv.fill(bg_rgb);
                live_badge(&mut cv, tagfont, paint::metrics(tagfont), 0, cy - rc.top as f32, bh, dpi);
                cv.blit(hdc, bx, rc.top);
                rc.right = bx - sc(dpi, 4);
            }
            let name_font = if row.talking { bold } else { font };
            SelectObject(hdc, name_font as _);
            SetTextColor(
                hdc,
                if row.talking {
                    rgb(20, 150, 60)
                } else if row.dim {
                    rgb(140, 140, 140)
                } else {
                    rgb(30, 30, 30)
                },
            );
            let vb_w = viewer_badge_w(bh);
            // Marks after the name: muted/deafened, then the play badge.
            let icon_w = if row.voice_icon != 0 { sc(dpi, 5) + sc(dpi, 14) } else { 0 };
            let badge_w = if row.viewer { sc(dpi, 6) + vb_w } else { 0 };
            if icon_w + badge_w > 0 {
                // Name, cut short if needed, then the marks right after it.
                rc.right = (rc.left + text_w(hdc, &row.text)).min(rc.right - icon_w - badge_w);
            }
            let fm = paint::metrics(name_font);
            let top = paint::baseline_for(fm, cy) - fm.ascent;
            let mut tr = RECT { left: rc.left, top, right: rc.right, bottom: top + fm.height };
            let t = wide(&row.text);
            DrawTextW(hdc, t.as_ptr(), -1, &mut tr, DT_SINGLELINE | DT_TOP | DT_END_ELLIPSIS | DT_NOPREFIX);
            if row.voice_icon != 0 {
                let mut cv = paint::Canvas::new(sc(dpi, 14), row_h);
                cv.fill(bg_rgb);
                voice_icon(&mut cv, row.voice_icon, sc(dpi, 7) as f32, cy - rc.top as f32, sc(dpi, 13) as f32);
                cv.blit(hdc, rc.right + sc(dpi, 5), rc.top);
            }
            if row.viewer {
                let mut cv = paint::Canvas::new(vb_w, row_h);
                cv.fill(bg_rgb);
                viewer_badge(&mut cv, 0, cy - rc.top as f32, bh);
                cv.blit(hdc, rc.right + icon_w + sc(dpi, 6), rc.top);
            }
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// Width of `s` in the font selected into `hdc`.
unsafe fn text_w(hdc: HDC, s: &str) -> i32 {
    let t: Vec<u16> = s.encode_utf16().collect();
    let mut sz = SIZE { cx: 0, cy: 0 };
    GetTextExtentPoint32W(hdc, t.as_ptr(), t.len() as i32, &mut sz);
    sz.cx
}

const SENS_MIN_DB: f32 = -80.0;

/// (bar left, bar right) inside a slider of client width `w`.
fn slider_bar(dpi: i32, w: i32, id: i32) -> (i32, i32) {
    if id == ID_OVCLEAR {
        // Shorter slider (the Move button sits next to it).
        return (sc(dpi, 80), w - sc(dpi, 36));
    }
    (sc(dpi, 92), w - sc(dpi, 46))
}

unsafe fn slider_set_from_x(hwnd: HWND, x: i32) {
    let dpi = with_ui(|u| u.dpi).unwrap_or(96);
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    let (l, r) = slider_bar(dpi, rc.right, GetDlgCtrlID(hwnd));
    let frac = ((x - l) as f32 / (r - l).max(1) as f32).clamp(0.0, 1.0);
    let sh = crate::voice::shared();
    let id = GetDlgCtrlID(hwnd);
    if id == ID_SENS {
        let db = SENS_MIN_DB + frac * -SENS_MIN_DB;
        sh.vad_db.store(db.round().to_bits(), Ordering::Relaxed);
    } else if id == ID_OVCLEAR {
        state().overlay_clear = (frac * 20.0).round() as u8 * 5; // 5% steps
        with_ui(|u| u.overlay_lines.clear());
        update_overlay();
    } else if id == ID_NSLVL {
        // 0% = off; otherwise RNNoise at that strength.
        let k = (frac * 20.0).round() / 20.0; // 5% steps
        sh.noise_suppression.store(k > 0.0, Ordering::Relaxed);
        if k > 0.0 {
            sh.ns_strength.store(k.to_bits(), Ordering::Relaxed);
        }
    } else {
        let mut v = frac * 2.0;
        if (v - 1.0).abs() < 0.04 {
            v = 1.0; // easy to land back on 100%
        }
        sh.input_volume.store(v.to_bits(), Ordering::Relaxed);
    }
    InvalidateRect(hwnd, null(), 0);
}

/// Discord-style slider. Sensitivity: the bar shows your live mic level
/// (green = loud enough to send, yellow = below the line) and the handle is
/// the line. Input volume: 0-200%.
unsafe extern "system" fn slider_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let x_of = |lp: LPARAM| (lp & 0xFFFF) as u16 as i16 as i32;
    match msg {
        WM_ERASEBKGND => 1,
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            slider_set_from_x(hwnd, x_of(lp));
            0
        }
        WM_MOUSEMOVE => {
            if GetCapture() == hwnd {
                slider_set_from_x(hwnd, x_of(lp));
            }
            0
        }
        WM_LBUTTONUP => {
            if GetCapture() == hwnd {
                ReleaseCapture();
                store::save_settings();
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let mem = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
            let old_bmp = SelectObject(mem, bmp as _);
            FillRect(mem, &rc, GetSysColorBrush(COLOR_BTNFACE));
            let (dpi, font) = with_ui(|u| (u.dpi, u.font)).unwrap_or((96, null_mut()));
            SelectObject(mem, font as _);
            SetBkMode(mem, TRANSPARENT as i32);
            SetTextColor(mem, rgb(30, 30, 30));

            let sh = crate::voice::shared();
            let id = GetDlgCtrlID(hwnd);
            let is_sens = id == ID_SENS;
            let (l, r) = slider_bar(dpi, rc.right, id);
            let bh = sc(dpi, 10);
            let top = (rc.bottom - bh) / 2;
            let fill = |x0: i32, x1: i32, color: COLORREF| {
                let b = CreateSolidBrush(color);
                let rr = RECT { left: x0, top, right: x1.max(x0), bottom: top + bh };
                FillRect(mem, &rr, b);
                DeleteObject(b as _);
            };
            fill(l, r, rgb(205, 205, 210));
            let (label, value, frac) = if is_sens {
                let thr = f32::from_bits(sh.vad_db.load(Ordering::Relaxed));
                let live = { let s = state(); s.joined.is_some() && s.voice_ready };
                if live {
                    let lvl = f32::from_bits(sh.vad_level.load(Ordering::Relaxed));
                    let lf = ((lvl - SENS_MIN_DB) / -SENS_MIN_DB).clamp(0.0, 1.0);
                    let color = if lvl > thr { rgb(60, 190, 90) } else { rgb(235, 185, 40) };
                    fill(l, l + ((r - l) as f32 * lf) as i32, color);
                }
                ("Sensitivity", format!("{:.0} dB", thr), (thr - SENS_MIN_DB) / -SENS_MIN_DB)
            } else if id == ID_OVCLEAR {
                let k = state().overlay_clear as f32 / 100.0;
                fill(l, l + ((r - l) as f32 * k) as i32, rgb(46, 150, 172));
                ("See-through", format!("{:.0}%", k * 100.0), k)
            } else if id == ID_NSLVL {
                let on = sh.noise_suppression.load(Ordering::Relaxed);
                let k = if on { f32::from_bits(sh.ns_strength.load(Ordering::Relaxed)) } else { 0.0 };
                fill(l, l + ((r - l) as f32 * k) as i32, rgb(140, 100, 200));
                ("Noise removal", if on { format!("{:.0}%", k * 100.0) } else { "off".into() }, k)
            } else {
                let v = f32::from_bits(sh.input_volume.load(Ordering::Relaxed));
                fill(l, l + ((r - l) as f32 * v / 2.0) as i32, rgb(70, 130, 220));
                ("Input volume", format!("{:.0}%", v * 100.0), v / 2.0)
            };
            // Handle
            let hx = l + ((r - l) as f32 * frac.clamp(0.0, 1.0)) as i32;
            let hw = sc(dpi, 3);
            let b = CreateSolidBrush(rgb(40, 40, 45));
            let hr = RECT { left: hx - hw, top: sc(dpi, 2), right: hx + hw, bottom: rc.bottom - sc(dpi, 2) };
            FillRect(mem, &hr, b);
            DeleteObject(b as _);

            let mut lr = RECT { left: sc(dpi, 2), top: 0, right: l - sc(dpi, 4), bottom: rc.bottom };
            let t = wide(label);
            DrawTextW(mem, t.as_ptr(), -1, &mut lr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            let mut vr = RECT { left: r + sc(dpi, 6), top: 0, right: rc.right, bottom: rc.bottom };
            let t = wide(&value);
            DrawTextW(mem, t.as_ptr(), -1, &mut vr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

            BitBlt(hdc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, old_bmp);
            DeleteObject(bmp as _);
            DeleteDC(mem);
            EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------------------
// Stream viewer window
// ---------------------------------------------------------------------------

static VIEW_HWND: std::sync::atomic::AtomicPtr<core::ffi::c_void> =
    std::sync::atomic::AtomicPtr::new(null_mut());

thread_local! {
    /// Saved placement while the viewer is fullscreen.
    static VIEW_FULL: std::cell::Cell<Option<WINDOWPLACEMENT>> = const { std::cell::Cell::new(None) };
    static VIEW_UI: RefCell<ViewUi> = RefCell::new(ViewUi::default());
}

/// Viewer control bar state (UI thread only).
struct ViewUi {
    bar: bool,
    last_move: std::time::Instant,
    dragging: bool,
    /// Volume before M muted the stream.
    unmute_to: Option<f32>,
}

impl Default for ViewUi {
    fn default() -> Self {
        Self { bar: true, last_move: std::time::Instant::now(), dragging: false, unmute_to: None }
    }
}

const VIEW_TIMER: usize = 1;
/// WM_MOUSELEAVE (sent after TrackMouseEvent with TME_LEAVE).
const WM_MOUSE_LEFT: u32 = 0x02A3;

/// Called from the video thread when a new picture is ready.
fn view_repaint() {
    let h = VIEW_HWND.load(Ordering::Acquire);
    if !h.is_null() {
        unsafe { InvalidateRect(h, null(), 0) };
    }
}

fn stream_volume() -> f32 {
    f32::from_bits(crate::video::STREAM_VOLUME.load(Ordering::Relaxed))
}

fn set_stream_volume(v: f32) {
    let mut v = v.clamp(0.0, 2.0);
    if (v - 1.0).abs() < 0.03 {
        v = 1.0; // easy to land back on 100%
    }
    crate::video::STREAM_VOLUME.store(v.to_bits(), Ordering::Relaxed);
}

fn is_pinned() -> bool {
    crate::video::STREAM_PIN.load(Ordering::Relaxed)
}

unsafe fn apply_pin(hwnd: HWND) {
    let after = if is_pinned() { HWND_TOPMOST } else { HWND_NOTOPMOST };
    SetWindowPos(hwnd, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
}

unsafe fn toggle_pin(hwnd: HWND) {
    crate::video::STREAM_PIN.store(!is_pinned(), Ordering::Relaxed);
    apply_pin(hwnd);
    store::save_settings();
    InvalidateRect(hwnd, null(), 0);
}

/// Open or close the viewer to match `state().watching`.
unsafe fn update_viewer() {
    let watching = state().watching.clone();
    let h = VIEW_HWND.load(Ordering::Acquire);
    match (watching, h.is_null()) {
        (Some(w), true) => {
            let dpi = with_ui(|u| u.dpi).unwrap_or(96);
            let style = WS_OVERLAPPEDWINDOW;
            let mut r = RECT { left: 0, top: 0, right: sc(dpi, 960), bottom: sc(dpi, 540) };
            AdjustWindowRect(&mut r, style, 0);
            let cls = wide("tinycord_view");
            let title = wide(&format!("Watching {}", w.name));
            let hwnd = CreateWindowExW(
                0,
                cls.as_ptr(),
                title.as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                r.right - r.left,
                r.bottom - r.top,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            VIEW_HWND.store(hwnd, Ordering::Release);
            VIEW_UI.with(|v| *v.borrow_mut() = ViewUi::default());
            ShowWindow(hwnd, SW_SHOW);
            apply_pin(hwnd);
            SetTimer(hwnd, VIEW_TIMER, 250, None);
        }
        (None, false) => {
            VIEW_HWND.store(null_mut(), Ordering::Release);
            DestroyWindow(h);
        }
        (Some(_), false) => {
            InvalidateRect(h, null(), 0);
        }
        (None, true) => {}
    }
}

unsafe fn is_fullscreen() -> bool {
    VIEW_FULL.with(|f| {
        let v = f.take();
        let some = v.is_some();
        f.set(v);
        some
    })
}

unsafe fn toggle_fullscreen(hwnd: HWND) {
    if let Some(wp) = VIEW_FULL.with(|f| f.take()) {
        SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize);
        SetWindowPlacement(hwnd, &wp);
        let after = if is_pinned() { HWND_TOPMOST } else { HWND_NOTOPMOST };
        SetWindowPos(hwnd, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED);
    } else {
        let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        GetWindowPlacement(hwnd, &mut wp);
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(mon, &mut mi);
        VIEW_FULL.with(|f| f.set(Some(wp)));
        SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
        let m = mi.rcMonitor;
        SetWindowPos(hwnd, HWND_TOP, m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED);
    }
    InvalidateRect(hwnd, null(), 0);
}

/// Where the control bar's parts are, for a `cw`x`ch` client area.
struct Bar {
    bar: RECT,
    pin: RECT,
    label: RECT,
    track: RECT,
    value: RECT,
    full: RECT,
}

/// A compact panel floating over the bottom middle of the picture (like
/// Discord's player), not a full-width strip.
fn bar_layout(dpi: i32, cw: i32, ch: i32) -> Bar {
    let h = sc(dpi, 40);
    let margin = sc(dpi, 12);
    let w = (cw - 2 * margin).min(sc(dpi, 520)).max(sc(dpi, 300));
    let left = (cw - w) / 2;
    let top = ch - margin - h;
    let (right, bottom) = (left + w, top + h);
    let pad = sc(dpi, 6);
    let (by, bb) = (top + pad, bottom - pad);
    let pin = RECT { left: left + pad, top: by, right: left + pad + sc(dpi, 70), bottom: bb };
    let full = RECT { left: right - pad - sc(dpi, 92), top: by, right: right - pad, bottom: bb };
    let label = RECT { left: pin.right + sc(dpi, 12), top, right: pin.right + sc(dpi, 66), bottom };
    let value = RECT { left: full.left - sc(dpi, 54), top, right: full.left - sc(dpi, 10), bottom };
    let mid = top + h / 2;
    let track = RECT {
        left: label.right + sc(dpi, 2),
        top: mid - sc(dpi, 2),
        right: (value.left - sc(dpi, 10)).max(label.right + sc(dpi, 40)),
        bottom: mid + sc(dpi, 2),
    };
    Bar { bar: RECT { left, top, right, bottom }, pin, label, track, value, full }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn view_bar(hwnd: HWND) -> Bar {
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    bar_layout(with_ui(|u| u.dpi).unwrap_or(96), rc.right, rc.bottom)
}

unsafe fn volume_from_x(hwnd: HWND, x: i32) {
    let b = view_bar(hwnd);
    let frac = (x - b.track.left) as f32 / (b.track.right - b.track.left).max(1) as f32;
    set_stream_volume(frac.clamp(0.0, 1.0) * 2.0);
    VIEW_UI.with(|v| v.borrow_mut().unmute_to = None);
    InvalidateRect(hwnd, null(), 0);
}

/// Mouse button down (or double-click) at x,y. Returns true if the bar took it.
unsafe fn bar_click(hwnd: HWND, x: i32, y: i32) -> bool {
    if !VIEW_UI.with(|v| v.borrow().bar) {
        return false;
    }
    let b = view_bar(hwnd);
    if !inside(&b.bar, x, y) {
        return false;
    }
    if inside(&b.pin, x, y) {
        toggle_pin(hwnd);
    } else if inside(&b.full, x, y) {
        toggle_fullscreen(hwnd);
    } else if x >= b.track.left - 8 && x <= b.track.right + 8 {
        VIEW_UI.with(|v| v.borrow_mut().dragging = true);
        SetCapture(hwnd);
        volume_from_x(hwnd, x);
    }
    true
}

/// Paint the control panel see-through over what's under it: `under(x, y)`
/// gives the picture's colour at a client pixel.
unsafe fn paint_bar(hdc: HDC, b: &Bar, dpi: i32, under: impl Fn(i32, i32) -> u32) {
    let (bw, bh) = (b.bar.right - b.bar.left, b.bar.bottom - b.bar.top);
    let mut c = paint::Canvas::new(bw, bh);
    for y in 0..bh {
        for x in 0..bw {
            let p = under(b.bar.left + x, b.bar.top + y);
            c.px[(y * bw + x) as usize] = [p as u8, (p >> 8) as u8, (p >> 16) as u8, 255];
        }
    }
    let (ox, oy) = (b.bar.left as f32, b.bar.top as f32);
    let rel = |r: &RECT| (r.left as f32 - ox, r.top as f32 - oy, r.right as f32 - ox, r.bottom as f32 - oy);
    c.round_rect(0.0, 0.0, bw as f32, bh as f32, sc(dpi, 12) as f32, paint::Rgb(18, 19, 22), 0.78);
    let font = with_ui(|u| u.vfont).unwrap_or(null_mut());
    let m = paint::metrics(font);
    let accent = paint::Rgb(88, 101, 242);
    let grey = paint::Rgb(64, 66, 73);
    let button = |c: &mut paint::Canvas, r: &RECT, col: paint::Rgb, text: &str| {
        let (x0, y0, x1, y1) = rel(r);
        c.round_rect(x0, y0, x1, y1, sc(dpi, 7) as f32, col, 1.0);
        let tw = paint::text_width(font, text);
        let x = (x0 + x1) as i32 / 2 - tw / 2;
        c.text(font, text, x, paint::baseline_for(m, (y0 + y1) / 2.0), tw + 2, paint::Rgb(255, 255, 255), 1.0);
    };
    let pinned = is_pinned();
    button(&mut c, &b.pin, if pinned { accent } else { grey }, if pinned { "Pinned" } else { "Pin" });
    button(&mut c, &b.full, grey, if is_fullscreen() { "Exit full" } else { "Fullscreen" });

    let cy = bh as f32 / 2.0;
    let soft = paint::Rgb(200, 200, 205);
    let (lx, ..) = rel(&b.label);
    c.text(font, "Volume", lx as i32, paint::baseline_for(m, cy), b.label.right - b.label.left, soft, 1.0);
    let vol = stream_volume();
    let value = if vol == 0.0 { "Muted".to_string() } else { format!("{:.0}%", vol * 100.0) };
    let (_, _, vx1, _) = rel(&b.value);
    let vw = paint::text_width(font, &value);
    c.text(font, &value, vx1 as i32 - vw, paint::baseline_for(m, cy), vw + 2, soft, 1.0);

    let (tx0, ty0, tx1, ty1) = rel(&b.track);
    let r = (ty1 - ty0) / 2.0;
    c.round_rect(tx0, ty0, tx1, ty1, r, paint::Rgb(78, 80, 88), 1.0);
    let x = tx0 + (tx1 - tx0) * (vol / 2.0).clamp(0.0, 1.0);
    c.round_rect(tx0, ty0, x.max(tx0 + 2.0 * r), ty1, r, accent, 1.0);
    // Mark at 100%.
    let mid = ((tx0 + tx1) / 2.0).round();
    c.round_rect(mid, ty0 - sc(dpi, 4) as f32, mid + 1.0, ty1 + sc(dpi, 4) as f32, 0.0, paint::Rgb(150, 150, 158), 1.0);
    c.circle(x, (ty0 + ty1) / 2.0, sc(dpi, 7) as f32, paint::Rgb(255, 255, 255), 1.0);
    c.blit(hdc, b.bar.left, b.bar.top);
}

unsafe extern "system" fn view_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let xy = |lp: LPARAM| ((lp & 0xFFFF) as u16 as i16 as i32, ((lp >> 16) & 0xFFFF) as u16 as i16 as i32);
    match msg {
        WM_SIZE => {
            let w = (lp & 0xFFFF) as u32;
            let h = ((lp >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                crate::video::TARGET_W.store(w, Ordering::Relaxed);
                crate::video::TARGET_H.store(h, Ordering::Relaxed);
            }
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            // Hide the bar after 1.5 s without mouse movement (not while
            // the mouse is on it, dragging, or there's no picture yet).
            let has_pic = !crate::video::rendered().lock().px.is_empty();
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            ScreenToClient(hwnd, &mut pt);
            let over_bar = inside(&view_bar(hwnd).bar, pt.x, pt.y);
            let hide = VIEW_UI.with(|v| {
                let v = v.borrow();
                v.bar && has_pic && !v.dragging && !over_bar && v.last_move.elapsed().as_millis() > 1500
            });
            if hide {
                VIEW_UI.with(|v| v.borrow_mut().bar = false);
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSE_LEFT => {
            // The mouse left the window: get the panel out of the way now.
            let hide = VIEW_UI.with(|v| {
                let mut v = v.borrow_mut();
                let hide = v.bar && !v.dragging && !crate::video::rendered().lock().px.is_empty();
                if hide {
                    v.bar = false;
                }
                hide
            });
            if hide {
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, _) = xy(lp);
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);
            let (was, dragging) = VIEW_UI.with(|v| {
                let mut v = v.borrow_mut();
                v.last_move = std::time::Instant::now();
                let was = v.bar;
                v.bar = true;
                (was, v.dragging)
            });
            if dragging {
                volume_from_x(hwnd, x);
            } else if !was {
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_SETCURSOR => {
            // Hide the mouse pointer in fullscreen once the bar is hidden.
            let hidden = !VIEW_UI.with(|v| v.borrow().bar);
            if hidden && is_fullscreen() && (lp & 0xFFFF) as u32 == HTCLIENT {
                SetCursor(null_mut());
                return 1;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            bar_click(hwnd, x, y);
            0
        }
        WM_LBUTTONUP => {
            if VIEW_UI.with(|v| std::mem::take(&mut v.borrow_mut().dragging)) {
                ReleaseCapture();
                store::save_settings();
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = xy(lp);
            if !bar_click(hwnd, x, y) {
                toggle_fullscreen(hwnd);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as u16 as i16 as f32 / 120.0;
            set_stream_volume(stream_volume() + delta * 0.05);
            VIEW_UI.with(|v| {
                let mut v = v.borrow_mut();
                v.bar = true;
                v.last_move = std::time::Instant::now();
                v.unmute_to = None;
            });
            store::save_settings();
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_KEYDOWN => {
            match wp as u32 {
                0x1B if is_fullscreen() => toggle_fullscreen(hwnd), // Esc
                0x7A => toggle_fullscreen(hwnd),                     // F11
                0x54 => toggle_pin(hwnd),                            // T / pin
                0x26 | 0x28 => {
                    // Up / Down: volume
                    let step = if wp as u32 == 0x26 { 0.05 } else { -0.05 };
                    set_stream_volume(stream_volume() + step);
                    store::save_settings();
                    VIEW_UI.with(|v| {
                        let mut v = v.borrow_mut();
                        v.bar = true;
                        v.last_move = std::time::Instant::now();
                    });
                    InvalidateRect(hwnd, null(), 0);
                }
                0x4D => {
                    // M: mute / unmute the stream
                    let back = VIEW_UI.with(|v| v.borrow_mut().unmute_to.take());
                    match back {
                        Some(v) => set_stream_volume(v),
                        None => {
                            let cur = stream_volume();
                            VIEW_UI.with(|v| v.borrow_mut().unmute_to = Some(if cur > 0.0 { cur } else { 1.0 }));
                            set_stream_volume(0.0);
                        }
                    }
                    store::save_settings();
                    VIEW_UI.with(|v| {
                        let mut v = v.borrow_mut();
                        v.bar = true;
                        v.last_move = std::time::Instant::now();
                    });
                    InvalidateRect(hwnd, null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let dpi = with_ui(|u| u.dpi).unwrap_or(96);
            let show_bar = VIEW_UI.with(|v| v.borrow().bar);
            let bar = bar_layout(dpi, rc.right, rc.bottom);
            if show_bar {
                // The panel is painted over the picture right after it
                // (see-through); keep the picture out of its box here so
                // it doesn't flicker.
                ExcludeClipRect(hdc, bar.bar.left, bar.bar.top, bar.bar.right, bar.bar.bottom);
            }
            let black = GetStockObject(BLACK_BRUSH) as HBRUSH;
            let pic = crate::video::rendered().lock();
            let status = crate::video::info().lock().1.clone();
            if pic.w > 0 && !pic.px.is_empty() {
                let (w, h) = (pic.w as i32, pic.h as i32);
                let x0 = ((rc.right - w) / 2).max(0);
                let y0 = ((rc.bottom - h) / 2).max(0);
                // Black bars around the picture.
                for r in [
                    RECT { left: 0, top: 0, right: rc.right, bottom: y0 },
                    RECT { left: 0, top: y0 + h, right: rc.right, bottom: rc.bottom },
                    RECT { left: 0, top: y0, right: x0, bottom: y0 + h },
                    RECT { left: x0 + w, top: y0, right: rc.right, bottom: y0 + h },
                ] {
                    if r.right > r.left && r.bottom > r.top {
                        FillRect(hdc, &r, black);
                    }
                }
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bi.bmiHeader.biWidth = w;
                bi.bmiHeader.biHeight = -h; // top-down
                bi.bmiHeader.biPlanes = 1;
                bi.bmiHeader.biBitCount = 32;
                bi.bmiHeader.biCompression = BI_RGB;
                SetDIBitsToDevice(
                    hdc,
                    x0,
                    y0,
                    w as u32,
                    h as u32,
                    0,
                    0,
                    0,
                    h as u32,
                    pic.px.as_ptr() as *const _,
                    &bi,
                    DIB_RGB_COLORS,
                );
            } else {
                FillRect(hdc, &rc, black);
            }
            if show_bar {
                SelectClipRgn(hdc, null_mut());
                let (pw, ph) = (pic.w as i32, pic.h as i32);
                let x0 = ((rc.right - pw) / 2).max(0);
                let y0 = ((rc.bottom - ph) / 2).max(0);
                let px = &pic.px;
                paint_bar(hdc, &bar, dpi, |x, y| {
                    let (u, v) = (x - x0, y - y0);
                    if u >= 0 && v >= 0 && u < pw && v < ph {
                        px[(v * pw + u) as usize]
                    } else {
                        0
                    }
                });
            }
            drop(pic);
            if !status.is_empty() {
                let font = with_ui(|u| u.ofont).unwrap_or(null_mut());
                SelectObject(hdc, font as _);
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, rgb(220, 220, 225));
                let mut tr = RECT { left: sc(dpi, 12), top: sc(dpi, 10), right: rc.right - sc(dpi, 12), bottom: bar.bar.top };
                let t = wide(&status);
                DrawTextW(hdc, t.as_ptr(), -1, &mut tr, DT_WORDBREAK | DT_NOPREFIX);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            // Close right away; the network side catches up.
            KillTimer(hwnd, VIEW_TIMER);
            state().watching = None;
            state::send(Cmd::StopWatch);
            VIEW_HWND.store(null_mut(), Ordering::Release);
            VIEW_FULL.with(|f| f.set(None));
            DestroyWindow(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// One overlay line: a person in our voice channel.
#[derive(Clone, PartialEq)]
struct OvLine {
    /// Who (for the profile picture); 0 = none.
    uid: u64,
    /// Their picture has arrived (so it shows up the moment it does).
    pic: bool,
    text: String,
    talking: bool,
    dim: bool,
    /// 0 = nothing, 1 = muted, 2 = deafened (red mark after the name).
    voice_icon: u8,
    /// Streaming (us or a friend): red "LIVE" badge after the name.
    live: bool,
    /// Watching our stream: soft cyan "play" badge after the name.
    viewer: bool,
    /// After our LIVE badge: "+2" = viewers who aren't in this channel.
    extra: String,
}

/// Lines for the overlay.
fn overlay_lines(moving: bool) -> Vec<OvLine> {
    // While being moved there's always something to grab.
    let sample = || {
        vec![OvLine {
            uid: 0,
            pic: false,
            text: "Drag me, then press Done".into(),
            talking: false,
            dim: false,
            voice_icon: 0,
            live: false,
            viewer: false,
            extra: String::new(),
        }]
    };
    let s = state();
    if s.overlay == 0 && !moving {
        return Vec::new();
    }
    let Some((g, c)) = s.joined else { return if moving { sample() } else { Vec::new() } };
    let members = s.members_of(g, c);
    let viewers: &[u64] = s.live.as_ref().map_or(&[], |l| &l.viewers[..]);
    let elsewhere = viewers.iter().filter(|v| !members.iter().any(|m| m.0 == **v)).count();
    let lines: Vec<OvLine> = members
        .into_iter()
        .map(|(uid, name, vs)| {
            let me_live = uid == s.me && s.live.is_some();
            OvLine {
                uid,
                pic: crate::avatar::get(uid).is_some(),
                text: name,
                talking: s.is_speaking(uid),
                dim: vs.mute || vs.deaf,
                voice_icon: if vs.deaf { 2 } else if vs.mute { 1 } else { 0 },
                live: me_live || vs.streaming,
                viewer: viewers.contains(&uid),
                extra: if me_live && elsewhere > 0 { format!("+{elsewhere}") } else { String::new() },
            }
        })
        // Speakers-only still keeps live people, so the LIVE badge doesn't
        // vanish.
        .filter(|l| l.talking || l.live || moving || !s.overlay_speakers_only)
        .collect();
    if lines.is_empty() && moving {
        sample()
    } else {
        lines
    }
}

// Badge colours (shared by the overlay and the member list).
const LIVE_RED: paint::Rgb = paint::Rgb(237, 66, 69);
const VIEWER_CYAN: paint::Rgb = paint::Rgb(46, 150, 172);
const WHITE: paint::Rgb = paint::Rgb(255, 255, 255);

/// One row of a picture dropdown (servers, DMs): a small round picture,
/// or the first letter on a blurple circle, then the name. `icon` false =
/// just the name (e.g. a server's text channels).
pub(crate) unsafe fn draw_pic_item(di: &DRAWITEMSTRUCT, pic: Option<std::sync::Arc<crate::avatar::Pic>>, icon: bool) {
    let Some((dpi, font, tagfont)) = with_ui(|u| (u.dpi, u.font, u.tagfont)) else { return };
    let hdc = di.hDC;
    let rc = di.rcItem;
    let selected = di.itemState & ODS_SELECTED != 0;
    let bg_c = GetSysColor(if selected { COLOR_HIGHLIGHT } else { COLOR_WINDOW });
    let brush = CreateSolidBrush(bg_c);
    FillRect(hdc, &rc, brush);
    DeleteObject(brush as _);
    if di.itemID == u32::MAX {
        return;
    }
    let n = SendMessageW(di.hwndItem, CB_GETLBTEXTLEN, di.itemID as usize, 0);
    if n < 0 {
        return;
    }
    let mut buf = vec![0u16; n as usize + 1];
    SendMessageW(di.hwndItem, CB_GETLBTEXT, di.itemID as usize, buf.as_mut_ptr() as isize);
    let text = String::from_utf16_lossy(&buf[..n as usize]);
    let mut x = rc.left + sc(dpi, 4);
    if icon {
        let (w, h) = (sc(dpi, 20), rc.bottom - rc.top);
        let bg = paint::Rgb((bg_c & 0xff) as u8, ((bg_c >> 8) & 0xff) as u8, ((bg_c >> 16) & 0xff) as u8);
        let mut cv = paint::Canvas::new(w, h);
        cv.fill(bg);
        let (cx, cy, r) = (w as f32 / 2.0, h as f32 / 2.0, sc(dpi, 8) as f32);
        match pic {
            Some(p) => cv.image_circle(&p, cx, cy, r),
            None => {
                cv.circle(cx, cy, r, paint::Rgb(88, 101, 242), 1.0);
                let letter: String = text.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_default();
                let tw = paint::text_width(tagfont, &letter);
                let m = paint::metrics(tagfont);
                cv.text(tagfont, &letter, (cx as i32) - tw / 2, paint::baseline_for(m, cy), tw + 2, WHITE, 1.0);
            }
        }
        cv.blit(hdc, rc.left + sc(dpi, 2), rc.top);
        x = rc.left + sc(dpi, 26);
    }
    SelectObject(hdc, font as _);
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, GetSysColor(if selected { COLOR_HIGHLIGHTTEXT } else { COLOR_WINDOWTEXT }));
    let mut tr = RECT { left: x, top: rc.top, right: rc.right - sc(dpi, 2), bottom: rc.bottom };
    let t = wide(&text);
    DrawTextW(hdc, t.as_ptr(), -1, &mut tr, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
}

/// Discord-style red for muted / deafened marks.
const MUTE_RED: paint::Rgb = paint::Rgb(242, 63, 66);

/// Muted (1) or deafened (2) mark: a crossed-out microphone or headphones,
/// `s` pixels square, centred at (cx, cy).
fn voice_icon(c: &mut paint::Canvas, kind: u8, cx: f32, cy: f32, s: f32) {
    let w = (s * 0.11).max(1.2);
    if kind == 2 {
        // Headphones: band over the top, two ear cups.
        c.half_ring(cx, cy + s * 0.04, s * 0.34, w, true, MUTE_RED, 1.0);
        for side in [-1.0f32, 1.0] {
            let x = cx + side * s * 0.34;
            c.round_rect(x - s * 0.1, cy - s * 0.02, x + s * 0.1, cy + s * 0.38, s * 0.06, MUTE_RED, 1.0);
        }
    } else {
        // Microphone: capsule, holder, stem and base.
        c.round_rect(cx - s * 0.15, cy - s * 0.44, cx + s * 0.15, cy + s * 0.1, s * 0.15, MUTE_RED, 1.0);
        c.half_ring(cx, cy - s * 0.04, s * 0.27, w, false, MUTE_RED, 1.0);
        c.line((cx, cy + s * 0.24), (cx, cy + s * 0.4), w, MUTE_RED, 1.0);
        c.line((cx - s * 0.17, cy + s * 0.42), (cx + s * 0.17, cy + s * 0.42), w, MUTE_RED, 1.0);
    }
    // The cross-out line.
    c.line((cx - s * 0.44, cy - s * 0.44), (cx + s * 0.44, cy + s * 0.44), w * 1.2, MUTE_RED, 1.0);
}

/// Width of the red "LIVE" badge in `font`.
unsafe fn live_badge_w(font: HFONT, dpi: i32) -> i32 {
    paint::text_width(font, "LIVE") + sc(dpi, 10)
}

/// Width of the "play" badge for a badge `h` pixels tall.
fn viewer_badge_w(h: i32) -> i32 {
    (h as f32 * 1.4).round() as i32
}

/// Red "LIVE" badge with its left edge at `x`, centred on the line `cy`.
unsafe fn live_badge(c: &mut paint::Canvas, font: HFONT, m: paint::Metrics, x: i32, cy: f32, h: i32, dpi: i32) {
    let w = live_badge_w(font, dpi);
    let y0 = (cy - h as f32 / 2.0).round();
    c.round_rect(x as f32, y0, (x + w) as f32, y0 + h as f32, h as f32 * 0.32, LIVE_RED, 1.0);
    let tw = paint::text_width(font, "LIVE");
    let baseline = paint::baseline_for(m, y0 + h as f32 / 2.0);
    c.text(font, "LIVE", x + (w - tw) / 2, baseline, tw + 2, WHITE, 1.0);
}

/// Soft cyan rounded badge with a white "play" triangle, like a video
/// player's play button.
fn viewer_badge(c: &mut paint::Canvas, x: i32, cy: f32, h: i32) {
    let w = viewer_badge_w(h) as f32;
    let (x, h) = (x as f32, h as f32);
    let y0 = (cy - h / 2.0).round();
    c.round_rect(x, y0, x + w, y0 + h, h * 0.32, VIEWER_CYAN, 1.0);
    let th = h * 0.52;
    let tw = th * 0.9;
    // Optical centre: a triangle looks centred a little right of its box.
    let mx = x + w / 2.0 + tw * 0.1;
    let my = y0 + h / 2.0;
    c.triangle([(mx - tw / 2.0, my - th / 2.0), (mx + tw / 2.0, my), (mx - tw / 2.0, my + th / 2.0)], WHITE, 1.0);
}

/// Lay out and paint the overlay: one see-through rounded pill per person
/// (like Discord's in-game overlay), nothing between them. `right` lines
/// the pills up on the right edge (overlay in a right-hand corner).
/// `bg` is the pills' opacity (0..1); `moving` adds a highlight around
/// everything (being dragged into place).
#[allow(clippy::too_many_arguments)]
unsafe fn render_overlay(
    lines: &[OvLine],
    note: Option<&state::Ping>,
    dpi: i32,
    font: HFONT,
    badge_font: HFONT,
    small_font: HFONT,
    right: bool,
    bg: f32,
    moving: bool,
) -> paint::Canvas {
    let h = sc(dpi, 24);
    let gap = sc(dpi, 4);
    let (pad_r, sp) = (sc(dpi, 10), sc(dpi, 7));
    let dot = sc(dpi, 8);
    let bh = sc(dpi, 15);
    let max_name = sc(dpi, 220);
    let fm = paint::metrics(font);
    let bm = paint::metrics(badge_font);
    let live_w = live_badge_w(badge_font, dpi);
    let layout: Vec<(i32, i32)> = lines
        .iter()
        .map(|l| {
            let name_w = paint::text_width(font, &l.text).min(max_name);
            let mut w = h + sc(dpi, 3) + name_w;
            if l.voice_icon != 0 {
                w += sc(dpi, 6) + sc(dpi, 14);
            }
            if l.viewer {
                w += sp + viewer_badge_w(bh);
            }
            if l.live {
                w += sp + live_w;
                if !l.extra.is_empty() {
                    w += sc(dpi, 5) + paint::text_width(badge_font, &l.extra);
                }
            }
            (name_w, w + pad_r)
        })
        .collect();
    // A ping card above the pills: picture, who/where, the message.
    let (card_w, card_h, card_gap) = (sc(dpi, 300), sc(dpi, 52), sc(dpi, 6));
    let card_space = if note.is_some() { card_h + if lines.is_empty() { 0 } else { card_gap } } else { 0 };
    let width = layout.iter().map(|x| x.1).max().unwrap_or(0).max(if note.is_some() { card_w } else { 1 });
    let n = lines.len() as i32;
    let pad = if moving { sc(dpi, 8) } else { 0 };
    let mut c = paint::Canvas::new(width + 2 * pad, card_space + n * h + (n - 1).max(0) * gap + 2 * pad);
    if moving {
        c.round_rect(0.0, 0.0, c.w as f32, c.h as f32, sc(dpi, 12) as f32, VIEWER_CYAN, 0.45);
    }
    if let Some(p) = note {
        let x0 = pad + if right { width - card_w } else { 0 };
        let (x0f, y0f) = (x0 as f32, pad as f32);
        // A little more solid than the pills: it's text to read.
        c.round_rect(x0f, y0f, x0f + card_w as f32, y0f + card_h as f32, sc(dpi, 12) as f32, paint::Rgb(18, 19, 22), bg.max(0.82));
        let r = sc(dpi, 15) as f32;
        let (ax, ay) = (x0f + sc(dpi, 12) as f32 + r, y0f + card_h as f32 / 2.0);
        match crate::avatar::get(p.author) {
            Some(pic) => c.image_circle(&pic, ax, ay, r),
            None => c.circle(ax, ay, r, paint::Rgb(88, 101, 242), 1.0),
        }
        let tx = (ax + r) as i32 + sc(dpi, 10);
        let max_w = x0 + card_w - sc(dpi, 10) - tx;
        let sm = paint::metrics(small_font);
        c.text(font, &p.title, tx, paint::baseline_for(fm, y0f + card_h as f32 * 0.34), max_w, paint::Rgb(240, 240, 244), 1.0);
        let body = if p.text.is_empty() { "(no text)" } else { &p.text };
        c.text(small_font, body, tx, paint::baseline_for(sm, y0f + card_h as f32 * 0.7), max_w, paint::Rgb(190, 190, 198), 1.0);
    }
    for (i, (l, (name_w, pill_w))) in lines.iter().zip(layout).enumerate() {
        let y0 = pad + card_space + i as i32 * (h + gap);
        let x0 = pad + if right { width - pill_w } else { 0 };
        c.round_rect(x0 as f32, y0 as f32, (x0 + pill_w) as f32, (y0 + h) as f32, h as f32 / 2.0, paint::Rgb(18, 19, 22), bg);
        let cy = y0 as f32 + h as f32 / 2.0;
        // Profile picture in the pill's round end (green ring when
        // talking, like Discord); a dot until the picture has arrived.
        let green = paint::Rgb(60, 235, 110);
        let ax = x0 as f32 + h as f32 / 2.0;
        let ar = h as f32 / 2.0 - sc(dpi, 3) as f32;
        match crate::avatar::get(l.uid) {
            Some(pic) => {
                if l.talking {
                    c.circle(ax, cy, ar + sc(dpi, 2) as f32, green, 1.0);
                    c.circle(ax, cy, ar + 0.5, paint::Rgb(18, 19, 22), 1.0);
                }
                c.image_circle(&pic, ax, cy, ar);
            }
            None => {
                let dot_c = if l.talking { green } else { paint::Rgb(112, 112, 120) };
                c.circle(ax, cy, dot as f32 / 2.0, dot_c, 1.0);
            }
        }
        let name_c = if l.talking {
            paint::Rgb(110, 255, 150)
        } else if l.dim {
            paint::Rgb(150, 150, 156)
        } else {
            paint::Rgb(235, 235, 240)
        };
        let mut x = x0 + h + sc(dpi, 3);
        // A soft shadow keeps names readable even with very see-through pills.
        c.text_shadowed(font, &l.text, x, paint::baseline_for(fm, cy), name_w, name_c, (dpi / 96).max(1));
        x += name_w;
        if l.voice_icon != 0 {
            x += sc(dpi, 6);
            voice_icon(&mut c, l.voice_icon, x as f32 + sc(dpi, 7) as f32, cy, sc(dpi, 14) as f32);
            x += sc(dpi, 14);
        }
        if l.viewer {
            x += sp;
            viewer_badge(&mut c, x, cy, bh);
            x += viewer_badge_w(bh);
        }
        if l.live {
            x += sp;
            live_badge(&mut c, badge_font, bm, x, cy, bh, dpi);
            x += live_w;
            if !l.extra.is_empty() {
                x += sc(dpi, 5);
                c.text(badge_font, &l.extra, x, paint::baseline_for(bm, cy), sc(dpi, 60), paint::Rgb(190, 190, 196), 1.0);
            }
        }
    }
    c
}

unsafe fn update_overlay() {
    let moving = OV_MOVING.load(Ordering::Relaxed);
    let Some((ov, old, ofont, tagfont, vfont, dpi)) =
        with_ui(|u| (u.overlay, u.overlay_lines.clone(), u.ofont, u.tagfont, u.vfont, u.dpi))
    else {
        return;
    };
    let lines = overlay_lines(moving);
    let note = NOTE.with(|n| n.borrow().clone()).filter(|_| state().overlay != 0);
    // (A card appearing / going clears `overlay_lines`, so this redraws.)
    if lines == old && !old.is_empty() {
        return;
    }
    with_ui(|u| u.overlay_lines = lines.clone());
    if lines.is_empty() && note.is_none() {
        ShowWindow(ov, SW_HIDE);
        return;
    }
    let (corner, xy, clear) = {
        let s = state();
        (s.overlay, s.overlay_xy, s.overlay_clear)
    };
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    // While moving, stay where the mouse put it.
    let mut cur: RECT = std::mem::zeroed();
    let here = (moving && IsWindowVisible(ov) != 0 && GetWindowRect(ov, &mut cur) != 0).then_some(cur);
    let right = match (here, corner) {
        (Some(r), _) => (r.left + r.right) / 2 > sw / 2,
        (None, 6) => xy.is_some_and(|(x, _)| x > sw / 2),
        (None, c) => matches!(c, 2 | 4),
    };
    let canvas =
        render_overlay(&lines, note.as_ref(), dpi, ofont, tagfont, vfont, right, 1.0 - clear as f32 / 100.0, moving);
    let (width, height) = (canvas.w, canvas.h);
    let m = sc(dpi, 12);
    let (x, y) = match (here, corner, xy) {
        // Keep the edge it's anchored by (right edge on the right half).
        (Some(r), ..) => (if right { r.right - width } else { r.left }, r.top),
        (None, 6, Some((x, y))) => (if right { x - width } else { x }, y),
        (None, 1, _) => (m, m),
        (None, 2, _) => (sw - width - m, m),
        (None, 3, _) => (m, sh - height - m),
        (None, 4, _) => (sw - width - m, sh - height - m),
        _ => (m, (sh - height) / 2),
    };
    let (x, y) = (x.clamp(0, (sw - width).max(0)), y.clamp(0, (sh - height).max(0)));
    canvas.show_layered(ov, x, y);
    SetWindowPos(ov, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
}

/// Move button: let the overlay be dragged (it stops being click-through
/// until Done), or finish.
unsafe fn toggle_overlay_move() {
    let moving = !OV_MOVING.load(Ordering::Relaxed);
    OV_MOVING.store(moving, Ordering::Relaxed);
    let Some((ov, c)) = with_ui(|u| {
        u.overlay_lines.clear();
        (u.overlay, u.c)
    }) else {
        return;
    };
    let ex = GetWindowLongPtrW(ov, GWL_EXSTYLE);
    let ex = if moving { ex & !(WS_EX_TRANSPARENT as isize) } else { ex | WS_EX_TRANSPARENT as isize };
    SetWindowLongPtrW(ov, GWL_EXSTYLE, ex);
    set_text(c[25], if moving { "Done" } else { "Move" });
    if !moving {
        save_overlay_spot(ov);
    }
    update_overlay();
}

/// Remember where the overlay was dragged to (custom spot).
unsafe fn save_overlay_spot(ov: HWND) {
    let mut r: RECT = std::mem::zeroed();
    if IsWindowVisible(ov) == 0 || GetWindowRect(ov, &mut r) == 0 {
        return;
    }
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let x = if (r.left + r.right) / 2 > sw / 2 { r.right } else { r.left };
    {
        let mut s = state();
        s.overlay = 6;
        s.overlay_xy = Some((x, r.top));
    }
    store::save_settings();
    if let Some(c) = with_ui(|u| u.c) {
        SendMessageW(c[11], CB_SETCURSEL, 6, 0);
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Drawn with UpdateLayeredWindow (per-pixel alpha), not WM_PAINT.
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            EndPaint(hwnd, &ps);
            0
        }
        // Being moved: the whole overlay is a drag handle.
        WM_NCHITTEST if OV_MOVING.load(Ordering::Relaxed) => HTCAPTION as isize,
        WM_TIMER if wp == OVERLAY_NOTE_TIMER => {
            KillTimer(hwnd, OVERLAY_NOTE_TIMER);
            NOTE.with(|n| *n.borrow_mut() = None);
            with_ui(|u| u.overlay_lines.clear());
            update_overlay();
            0
        }
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_EXITSIZEMOVE => {
            save_overlay_spot(hwnd);
            with_ui(|u| u.overlay_lines.clear());
            update_overlay();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}


#[cfg(test)]
mod overlay_preview {
    use super::*;

    /// Write premultiplied BGRA over a background as a 24-bit BMP.
    fn save_bmp(path: &str, w: i32, h: i32, px: &[[u8; 3]]) {
        let row = ((w * 3 + 3) / 4 * 4) as usize;
        let size = 54 + row * h as usize;
        let mut f = Vec::with_capacity(size);
        f.extend_from_slice(b"BM");
        f.extend_from_slice(&(size as u32).to_le_bytes());
        f.extend_from_slice(&[0; 4]);
        f.extend_from_slice(&54u32.to_le_bytes());
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&w.to_le_bytes());
        f.extend_from_slice(&h.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&24u16.to_le_bytes());
        f.extend_from_slice(&[0; 24]);
        for y in (0..h).rev() {
            let start = f.len();
            for x in 0..w {
                f.extend_from_slice(&px[(y * w + x) as usize]);
            }
            f.resize(start + row, 0);
        }
        std::fs::write(path, f).unwrap();
    }

    /// The overlay drawn over a busy "game" background, and the list
    /// badges on white. Set TINYCORD_PREVIEW to a folder to save BMPs.
    #[test]
    fn overlay_and_badges() {
        unsafe {
            let dpi = 120;
            let font = make_font_q(dpi, 11, FW_SEMIBOLD as i32, ANTIALIASED_QUALITY as u32);
            let tag = make_font_q(dpi, 7, FW_BOLD as i32, ANTIALIASED_QUALITY as u32);
            let line = |t: &str, talking, dim, live, viewer, extra: &str| OvLine {
                uid: 0,
                pic: false,
                text: t.into(),
                talking,
                dim,
                voice_icon: if dim { 2 } else { 0 },
                live,
                viewer,
                extra: extra.into(),
            };
            let lines = vec![
                line("Miles", false, false, true, false, "+2"),
                line("FREDDYTINO", true, false, true, true, ""),
                line("มหาหมาเห่า", false, true, false, true, ""),
            ];
            let small = make_font_q(dpi, 9, FW_SEMIBOLD as i32, ANTIALIASED_QUALITY as u32);
            let c = render_overlay(&lines, None, dpi, font, tag, small, false, 0.55, false);
            let moved = render_overlay(&lines, None, dpi, font, tag, small, false, 0.55, true);
            let ping = state::Ping {
                guild: 0,
                channel: 0,
                author: 0,
                title: "FREDDYTINO".into(),
                text: "yo you coming? we're starting the next match in 2 min".into(),
            };
            let with_note = render_overlay(&lines, Some(&ping), dpi, font, tag, small, false, 0.55, false);
            assert!(with_note.h > c.h && with_note.w >= sc(dpi, 300), "ping card on top");
            assert!(moved.w > c.w && moved.px[(2 * moved.w + moved.w / 2) as usize][3] > 0, "highlight while moving");
            assert!(c.w > 100 && c.h > 3 * sc(dpi, 24));
            // Between two pills (the gap) everything is see-through.
            let gap_y = sc(dpi, 24) + 1;
            assert!((0..c.w).all(|x| c.px[(gap_y * c.w + x) as usize][3] == 0), "gap must be transparent");
            // Past the end of the shortest pill too.
            assert_eq!(c.px[(sc(dpi, 24) * 2 + sc(dpi, 8) + 12) as usize * c.w as usize + (c.w - 2) as usize][3], 0);

            let Ok(dir) = std::env::var("TINYCORD_PREVIEW") else { return };
            let c = with_note;
            // Composite over a stripy, colourful "game".
            let (w, h) = (c.w + 40, c.h + 40);
            let mut out = vec![[0u8; 3]; (w * h) as usize];
            for y in 0..h {
                for x in 0..w {
                    let g = if (x / 12 + y / 12) % 2 == 0 { [60, 170, 230] } else { [200, 120, 60] };
                    let mut p = [g[0] as f32, g[1] as f32, g[2] as f32];
                    let (cx, cy) = (x - 20, y - 20);
                    if cx >= 0 && cy >= 0 && cx < c.w && cy < c.h {
                        let s = c.px[(cy * c.w + cx) as usize];
                        let a = s[3] as f32 / 255.0;
                        for k in 0..3 {
                            p[k] = s[k] as f32 + p[k] * (1.0 - a);
                        }
                    }
                    out[(y * w + x) as usize] = [p[0] as u8, p[1] as u8, p[2] as u8];
                }
            }
            save_bmp(&format!("{dir}/overlay.bmp"), w, h, &out);

            // List row: name + play badge, LIVE badge on the right, on white.
            let row_h = sc(dpi, 20);
            let mut cv = paint::Canvas::new(sc(dpi, 220), row_h);
            cv.fill(paint::Rgb(255, 255, 255));
            let cy = row_h as f32 / 2.0;
            let list_font = make_font_q(dpi, 9, FW_NORMAL as i32, ANTIALIASED_QUALITY as u32);
            let fm = paint::metrics(list_font);
            let nw = cv.text(list_font, "FREDDYTINO", 4, paint::baseline_for(fm, cy), 200, paint::Rgb(30, 30, 30), 1.0);
            viewer_badge(&mut cv, 4 + nw + sc(dpi, 6), cy, sc(dpi, 14));
            let lw = live_badge_w(tag, dpi);
            let lx = cv.w - lw - 4;
            live_badge(&mut cv, tag, paint::metrics(tag), lx, cy, sc(dpi, 14), dpi);
            let px: Vec<[u8; 3]> = cv.px.iter().map(|p| [p[0], p[1], p[2]]).collect();
            save_bmp(&format!("{dir}/list_row.bmp"), cv.w, cv.h, &px);
        }
    }
}
