//! Freeze-frame capture overlay: a fullscreen frozen snapshot of the monitor,
//! dimmed; hovering highlights whole windows (z-order hit test on DWM frame
//! bounds), dragging selects a region with a live size readout and a pixel
//! loupe. Hold Space mid-drag to move the selection. Click picks a window,
//! drag picks a region, Esc drops a drag and otherwise cancels.

use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};

use anyhow::{Context, Result};
use image::RgbaImage;
use rayon::prelude::*;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, EnumDisplayMonitors,
    FillRect, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, RoundRect, SelectObject,
    SetBkColor, SetBkMode, SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_SINGLELINE,
    DT_VCENTER, FF_DONTCARE, HBITMAP, HDC, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST, OPAQUE,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::Graphics::Gdi::{SetStretchBltMode, StretchBlt, COLORONCOLOR};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
    GetClassNameW, GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetCursor, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_EXSTYLE, HC_ACTION, HWND_TOPMOST, IDC_ARROW,
    IDC_CROSS, KBDLLHOOKSTRUCT, MSG, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, WH_KEYBOARD_LL,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCCREATE, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

const WHITE: COLORREF = COLORREF(0x00FFFFFF);

const DRAG_THRESHOLD: i32 = 6;

/// Toolbar measurements in device pixels.
///
/// The process is per-monitor DPI aware, so Windows scales nothing for it.
/// Left as raw pixels, the toolbar rendered at half its intended size on a
/// 200% display. Everything is measured for the monitor the toolbar opens on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ToolbarMetrics {
    /// Character height for the toolbar font.
    font_px: i32,
    btn_pad: i32,
    btn_gap: i32,
    pill_pad: i32,
    /// Width reserved for the delay chip's dropdown caret, reserved out of
    /// the chip's own measured width so the caret never crowds the label.
    caret_w: i32,
    /// Added to the text height to get a button's height.
    btn_extra_h: i32,
    /// Gap between the top of the monitor and the toolbar.
    top_offset: i32,
    pill_radius: i32,
    btn_radius: i32,
    list_radius: i32,
    row_radius: i32,
    /// Gap between the delay chip and its list.
    list_gap: i32,
    row_inset_x: i32,
    row_inset_y: i32,
    /// Offset of the size readout from the drag corner, and the room kept
    /// for it at the right and bottom edges.
    readout_offset: i32,
    readout_w: i32,
    readout_h: i32,
    /// Screen pixels per captured pixel in the loupe.
    loupe_cell: i32,
}

fn toolbar_metrics(scale: f32) -> ToolbarMetrics {
    let sc = |value: i32| crate::dpi::px(value, scale);
    ToolbarMetrics {
        font_px: sc(15),
        btn_pad: sc(16),
        btn_gap: sc(6),
        pill_pad: sc(9),
        caret_w: sc(22),
        btn_extra_h: sc(12),
        top_offset: sc(26),
        pill_radius: sc(20),
        btn_radius: sc(12),
        list_radius: sc(10),
        row_radius: sc(8),
        list_gap: sc(6),
        row_inset_x: sc(3),
        row_inset_y: sc(2),
        readout_offset: sc(14),
        readout_w: sc(90),
        readout_h: sc(24),
        loupe_cell: sc(8),
    }
}

// The frozen overlay is modal even when Windows rejects a foreground request
// (common immediately after a tray menu closes). Route keyboard input directly
// to it and suppress delivery to the previously focused application.
static OVERLAY_KEY_TARGET: AtomicIsize = AtomicIsize::new(0);
static OVERLAY_KEYS_DOWN: AtomicU32 = AtomicU32::new(0);
/// Virtual keys whose key-down the guard swallowed, one bit each.
static OVERLAY_SWALLOWED: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

const SPACE_BIT: u32 = 7;

/// Whether Space is held, as the keyboard guard saw it.
fn space_held() -> bool {
    OVERLAY_KEYS_DOWN.load(Ordering::SeqCst) & (1 << SPACE_BIT) != 0
}

/// Captured pixels across the loupe. Odd, so one sits under the cursor.
const LOUPE_CELLS: i32 = 15;

/// One mouse move of a region drag. Normally the far corner follows the
/// cursor. With Space held the whole selection moves instead, kept inside
/// `bounds` (the overlay's size) so it cannot be pushed off the screen.
fn drag_step(
    start: POINT,
    to: POINT,
    pt: POINT,
    moving: bool,
    bounds: (i32, i32),
) -> (POINT, POINT) {
    if !moving {
        return (start, pt);
    }
    let (min_x, max_x) = (start.x.min(to.x), start.x.max(to.x));
    let (min_y, max_y) = (start.y.min(to.y), start.y.max(to.y));
    let dx = (pt.x - to.x).clamp(-min_x, (bounds.0 - max_x).max(-min_x));
    let dy = (pt.y - to.y).clamp(-min_y, (bounds.1 - max_y).max(-min_y));
    let shift = |p: POINT| POINT {
        x: p.x + dx,
        y: p.y + dy,
    };
    (shift(start), shift(to))
}

/// Where the loupe goes: past the size readout below and right of the
/// cursor, flipped to the other side near the right or bottom edge.
fn loupe_origin(at: POINT, size: i32, offset: i32, below: i32, bounds: (i32, i32)) -> POINT {
    let x = if at.x + offset + size <= bounds.0 {
        at.x + offset
    } else {
        at.x - offset - size
    };
    let y = if at.y + offset + below + size <= bounds.1 {
        at.y + offset + below
    } else {
        at.y - offset - size
    };
    POINT {
        x: x.clamp(0, (bounds.0 - size).max(0)),
        y: y.clamp(0, (bounds.1 - size).max(0)),
    }
}

/// The magnified frozen pixels around `at`, so a region edge can be put on
/// the exact pixel. Nearest-neighbour, with the centre pixel outlined.
unsafe fn draw_loupe(hdc: HDC, state: &State, at: POINT) {
    let m = state.metrics;
    let size = LOUPE_CELLS * m.loupe_cell;
    let origin = loupe_origin(
        at,
        size,
        m.readout_offset,
        m.readout_h + m.readout_offset / 2,
        (state.width, state.height),
    );
    SetStretchBltMode(hdc, COLORONCOLOR);
    let _ = StretchBlt(
        hdc,
        origin.x,
        origin.y,
        size,
        size,
        Some(state.bright_dc),
        at.x - LOUPE_CELLS / 2,
        at.y - LOUPE_CELLS / 2,
        LOUPE_CELLS,
        LOUPE_CELLS,
        SRCCOPY,
    );
    let frame = RECT {
        left: origin.x - 1,
        top: origin.y - 1,
        right: origin.x + size + 1,
        bottom: origin.y + size + 1,
    };
    frame_rect(hdc, &frame, 1, WHITE);
    let centre = (LOUPE_CELLS / 2) * m.loupe_cell;
    let cell = RECT {
        left: origin.x + centre,
        top: origin.y + centre,
        right: origin.x + centre + m.loupe_cell,
        bottom: origin.y + centre + m.loupe_cell,
    };
    frame_rect(hdc, &cell, 1, state.theme.accent);
}

fn shortcut_bit(vk: u32) -> Option<u32> {
    match vk as u16 {
        key if key == VK_ESCAPE.0 => Some(0),
        0x46 => Some(3), // F
        0x56 => Some(4), // V
        0x53 => Some(5), // S
        // Without this the D shortcut only works when the overlay already
        // owns the foreground; the hook is what covers the case where it
        // does not, which is exactly when shortcuts matter most.
        0x44 => Some(6), // D
        // Held mid-drag to move the selection. Its bit stays set while it is
        // down, which is how the overlay knows: the guard swallows it before
        // the window's own key state could see it.
        0x20 => Some(SPACE_BIT), // Space
        _ => None,
    }
}

/// What the keyboard guard does with one key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyVerdict {
    /// Keep the event from Windows and the focused app.
    Swallow,
    /// Hand it to the next hook untouched.
    Pass,
}

/// Decide one key event for the guard.
///
/// `swallowed` is a bitset of virtual keys whose key-down this guard kept
/// from Windows. A key-up is swallowed only when its key-down was: Windows
/// updates its key state from the events it is allowed to see, so swallowing
/// the release of a key it saw go down (Alt or Win held while PrtScn was
/// pressed) leaves that key logically stuck after the overlay closes.
///
/// `was_down` is what Windows believed about this key before the event. A
/// key-down for a key Windows already has down, which this guard never
/// swallowed, is the auto-repeat of a key held since before the overlay
/// opened. It passes too, or its release would be recorded as ours and eaten.
fn key_verdict(swallowed: &mut [u64; 4], vk: u32, is_up: bool, was_down: bool) -> KeyVerdict {
    let Some(word) = swallowed.get_mut((vk / 64) as usize) else {
        return KeyVerdict::Pass;
    };
    let mask = 1u64 << (vk % 64);
    let ours = *word & mask != 0;
    if is_up {
        *word &= !mask;
        return if ours {
            KeyVerdict::Swallow
        } else {
            KeyVerdict::Pass
        };
    }
    if was_down && !ours {
        return KeyVerdict::Pass;
    }
    *word |= mask;
    KeyVerdict::Swallow
}

fn load_swallowed() -> [u64; 4] {
    std::array::from_fn(|i| OVERLAY_SWALLOWED[i].load(Ordering::SeqCst))
}

fn store_swallowed(set: [u64; 4]) {
    for (slot, word) in OVERLAY_SWALLOWED.iter().zip(set) {
        slot.store(word, Ordering::SeqCst);
    }
}

unsafe extern "system" fn overlay_keyboard_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let target = OVERLAY_KEY_TARGET.load(Ordering::SeqCst);
    if code == HC_ACTION as i32 && target != 0 {
        let is_up = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(false),
            WM_KEYUP | WM_SYSKEYUP => Some(true),
            _ => None,
        };
        if let Some(is_up) = is_up {
            let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            // A low-level hook runs before Windows updates its own state for
            // the key, so this is the state from before this event.
            let was_down = GetAsyncKeyState(key.vkCode as i32) as u16 & 0x8000 != 0;
            // The hook only ever runs on the overlay's thread, so the
            // load-then-store cannot race another writer.
            let mut swallowed = load_swallowed();
            let verdict = key_verdict(&mut swallowed, key.vkCode, is_up, was_down);
            store_swallowed(swallowed);
            if verdict == KeyVerdict::Pass {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            if let Some(bit) = shortcut_bit(key.vkCode) {
                let mask = 1u32 << bit;
                if is_up {
                    OVERLAY_KEYS_DOWN.fetch_and(!mask, Ordering::SeqCst);
                } else if OVERLAY_KEYS_DOWN.fetch_or(mask, Ordering::SeqCst) & mask == 0 {
                    let hwnd = HWND(target as *mut _);
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_KEYDOWN,
                        WPARAM(key.vkCode as usize),
                        LPARAM(0),
                    );
                }
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub enum Selection {
    /// Live WGC of `hwnd` when possible; `frozen` is the freeze-frame crop
    /// under the highlight and is used whenever WGC rejects the window.
    /// `delayed` says the overlay was the reopen after a countdown, where the
    /// freeze is the capture: the menu or tooltip it waited for is in the
    /// frozen crop and gone from the live window.
    Window {
        hwnd: HWND,
        frozen: RgbaImage,
        delayed: bool,
    },
    Region(RgbaImage),
    /// Close the overlay, count down, and open it again. The freeze happens
    /// when the overlay opens, so a menu can only be caught by getting out of
    /// the way first and re-freezing afterwards. The payload is the delay to
    /// arm: the value the chip was already showing, or a new one picked from
    /// the in-overlay list, which also becomes the new default.
    Delay(u32),
    /// Record instead of capture — carries virtual-screen geometry.
    RecordWindow(HWND),
    RecordRegion(RECT, HMONITOR),
    /// Scroll-capture a window or region. The point is the user's intended
    /// wheel target in virtual-screen coordinates.
    ScrollWindow(HWND, POINT),
    ScrollRegion(RECT, HMONITOR, POINT),
}

/// Virtual-screen rect to overlay-local, clipped to the overlay's own bounds.
///
/// Every edge is held inside the overlay, not just the one each is likely to
/// escape from: a rect entirely off one side would otherwise keep a negative
/// `right` or a `left` past `width` and come back inverted. Callers filter
/// non-intersecting windows already, so this costs nothing on the real path —
/// it just stops the answer depending on them having done so.
fn clamp_to_overlay(r: RECT, bounds: RECT, width: i32, height: i32) -> RECT {
    RECT {
        left: (r.left - bounds.left).clamp(0, width),
        top: (r.top - bounds.top).clamp(0, height),
        right: (r.right - bounds.left).clamp(0, width),
        bottom: (r.bottom - bounds.top).clamp(0, height),
    }
}

fn crop_frozen(frozen: &RgbaImage, r: RECT) -> RgbaImage {
    image::imageops::crop_imm(
        frozen,
        r.left.max(0) as u32,
        r.top.max(0) as u32,
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    )
    .to_image()
}

#[derive(Clone, Copy, PartialEq)]
enum Btn {
    Screen,
    Record,
    Scroll,
    Delay,
    Close,
}

fn shortcut_button(vk: u16) -> Option<Btn> {
    match vk {
        0x46 => Some(Btn::Screen), // F
        0x56 => Some(Btn::Record), // V
        0x53 => Some(Btn::Scroll), // S
        0x44 => Some(Btn::Delay),  // D
        _ => None,
    }
}

struct Button {
    rect: RECT,
    btn: Btn,
    label: Vec<u16>,
    /// Only meaningful for `Btn::Delay`: the trailing sub-rect that opens the
    /// delay list, carved out of `rect` rather than a separate widget so
    /// hover/paint stay driven by the same button entry.
    caret_rect: RECT,
}

/// The caret sits flush against the button's trailing edge, `caret_w` wide.
fn delay_caret_rect(button_rect: RECT, caret_w: i32) -> RECT {
    RECT {
        left: button_rect.right - caret_w,
        top: button_rect.top,
        right: button_rect.right,
        bottom: button_rect.bottom,
    }
}

/// Lay out the delay-choice list against its anchor button, one row per
/// choice, left/right-aligned with the button. Opens downward when
/// `open_below`, else upward — the caller decides based on whether the
/// monitor actually has room below the chip, so the list never runs off a
/// short or heavily DPI-scaled monitor.
fn delay_list_rects(
    anchor: RECT,
    item_h: i32,
    gap: i32,
    choices: &[u32],
    open_below: bool,
) -> Vec<(RECT, u32)> {
    let list_h = item_h * choices.len() as i32;
    let mut top = if open_below {
        anchor.bottom + gap
    } else {
        anchor.top - gap - list_h
    };
    let mut items = Vec::with_capacity(choices.len());
    for &seconds in choices {
        items.push((
            RECT {
                left: anchor.left,
                top,
                right: anchor.right,
                bottom: top + item_h,
            },
            seconds,
        ));
        top += item_h;
    }
    items
}

struct WinEntry {
    /// Some = capture this window via WGC. None = crop the frozen image at
    /// `rect` (taskbar, desktop) — those are never occluded, and the shell's
    /// layer windows capture wrong through WGC.
    hwnd: Option<HWND>,
    /// Overlay-local rect, clamped to the monitor.
    rect: RECT,
}

struct State {
    frozen: RgbaImage,
    dim_dc: HDC,
    bright_dc: HDC,
    dim_bmp: HBITMAP,
    bright_bmp: HBITMAP,
    width: i32,
    height: i32,
    windows: Vec<WinEntry>,
    hover: Option<usize>,
    pressed: Option<POINT>,
    drag_to: Option<POINT>,
    selection: Option<Option<Selection>>,
    /// Persistent back buffer — repainting on every mouse move must not
    /// reallocate a monitor-sized bitmap.
    back: Option<(HDC, HBITMAP)>,
    font: windows::Win32::Graphics::Gdi::HFONT,
    buttons: Vec<Button>,
    toolbar_rect: RECT,
    toolbar_hover: i32,
    /// Virtual-screen origin, for cursor-to-local conversions.
    origin: POINT,
    /// Local rects of every monitor, for Screen/desktop targets.
    monitors: Vec<RECT>,
    theme: crate::theme::Theme,
    /// Record mode armed: selections start a recording.
    recording: bool,
    /// Scroll mode armed: selections start a scrolling capture.
    scrolling: bool,
    /// This overlay is the second half of a delayed capture. The delay chip
    /// stays lit so the reopen reads as a continuation rather than the
    /// overlay having bounced back for no reason, and a window pick keeps
    /// the frozen pixels instead of capturing the window again.
    delayed: bool,
    /// The delay the chip currently reads and would arm. Only changes when
    /// the in-overlay list picks a different one; picking arms immediately,
    /// so this never drifts from what is on screen.
    delay_secs: u32,
    /// Toolbar button height, kept for laying out the delay list's rows to
    /// match without re-measuring text.
    btn_h: i32,
    /// Toolbar measurements for the monitor it opened on.
    metrics: ToolbarMetrics,
    delay_list_open: bool,
    delay_list: Vec<(RECT, u32)>,
    delay_list_hover: i32,
    /// Set when WM_LBUTTONDOWN closes the list because a caret click missed
    /// every row. Without this, the matching WM_LBUTTONUP a moment later
    /// still lands on the caret and reopens the list it just closed, so a
    /// second caret click closes-then-reopens instead of toggling closed.
    suppress_next_click: bool,
}

unsafe fn state_of(hwnd: HWND) -> Option<&'static mut State> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    ptr.as_mut()
}

/// Allocate a 32bpp DIB-backed memory DC for one overlay layer.
unsafe fn make_layer_storage(reference: HDC, w: i32, h: i32) -> (HDC, HBITMAP, *mut u8) {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(Some(reference), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        .expect("CreateDIBSection");
    let dc = CreateCompatibleDC(Some(reference));
    SelectObject(dc, bmp.into());
    (dc, bmp, bits.cast())
}

fn write_overlay_layers(src: &[u8], dim: &mut [u8], bright: &mut [u8], dim_mul: f32) {
    debug_assert_eq!(src.len(), dim.len());
    debug_assert_eq!(src.len(), bright.len());
    // LUT beats per-pixel float math over a multi-megapixel desktop. Produce
    // both DIBs while the source pixel is hot instead of traversing it twice.
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = (i as f32 * dim_mul) as u8;
    }
    dim.par_chunks_exact_mut(4)
        .zip(bright.par_chunks_exact_mut(4))
        .zip(src.par_chunks_exact(4))
        .for_each(|((dim, bright), src)| {
            dim.copy_from_slice(&[
                lut[src[2] as usize],
                lut[src[1] as usize],
                lut[src[0] as usize],
                255,
            ]);
            bright.copy_from_slice(&[src[2], src[1], src[0], 255]);
        });
}

/// Create the dim and bright overlay DIBs in a single parallel traversal.
unsafe fn make_layers(reference: HDC, img: &RgbaImage) -> (HDC, HBITMAP, HDC, HBITMAP) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let len = (w * h * 4) as usize;
    let (dim_dc, dim_bmp, dim_bits) = make_layer_storage(reference, w, h);
    let (bright_dc, bright_bmp, bright_bits) = make_layer_storage(reference, w, h);
    let dim = std::slice::from_raw_parts_mut(dim_bits, len);
    let bright = std::slice::from_raw_parts_mut(bright_bits, len);
    write_overlay_layers(img.as_raw(), dim, bright, 0.42);
    (dim_dc, dim_bmp, bright_dc, bright_bmp)
}

fn norm_rect(a: POINT, b: POINT) -> RECT {
    RECT {
        left: a.x.min(b.x),
        top: a.y.min(b.y),
        right: a.x.max(b.x),
        bottom: a.y.max(b.y),
    }
}

/// Inset frame: all four edges stay visible even when the rect spans the
/// whole monitor (a maximized window must read as "selected", not as a
/// stray line above the taskbar).
unsafe fn frame_rect(hdc: HDC, r: &RECT, thickness: i32, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    let t = thickness;
    for rr in [
        RECT {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.top + t,
        },
        RECT {
            left: r.left,
            top: r.bottom - t,
            right: r.right,
            bottom: r.bottom,
        },
        RECT {
            left: r.left,
            top: r.top,
            right: r.left + t,
            bottom: r.bottom,
        },
        RECT {
            left: r.right - t,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        },
    ] {
        FillRect(hdc, &rr, brush);
    }
    let _ = DeleteObject(brush.into());
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// The capture toolbar: Screen / Record / Scroll / Delay / close. Hovering
/// picks a window and dragging picks a region, so neither needs a mode. Snipping-Tool
/// table stakes, drawn in plain GDI.
unsafe fn draw_toolbar(hdc: HDC, state: &State) {
    let pill = state.toolbar_rect;
    let brush = CreateSolidBrush(state.theme.panel);
    let pen = CreatePen(PS_SOLID, 1, state.theme.chip_line);
    let old_brush = SelectObject(hdc, brush.into());
    let old_pen = SelectObject(hdc, pen.into());
    let radius = state.metrics.pill_radius;
    let _ = RoundRect(
        hdc,
        pill.left,
        pill.top,
        pill.right,
        pill.bottom,
        radius,
        radius,
    );
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    let _ = DeleteObject(brush.into());
    let _ = DeleteObject(pen.into());

    SelectObject(hdc, state.font.into());
    SetBkMode(hdc, TRANSPARENT);
    for (i, b) in state.buttons.iter().enumerate() {
        let selected = (b.btn == Btn::Record && state.recording)
            || (b.btn == Btn::Scroll && state.scrolling)
            || (b.btn == Btn::Delay && (state.delayed || state.delay_list_open));
        // Accent fill plus accent_text, the same pair settings and recdone
        // use. High Contrast maps chip and panel to the same system color,
        // so a chip-filled accent-labelled button would read as unselected.
        if selected {
            let bg = CreateSolidBrush(state.theme.accent);
            let nopen = CreatePen(PS_SOLID, 1, state.theme.accent);
            let ob = SelectObject(hdc, bg.into());
            let op = SelectObject(hdc, nopen.into());
            let _ = RoundRect(
                hdc,
                b.rect.left,
                b.rect.top,
                b.rect.right,
                b.rect.bottom,
                state.metrics.btn_radius,
                state.metrics.btn_radius,
            );
            SelectObject(hdc, ob);
            SelectObject(hdc, op);
            let _ = DeleteObject(bg.into());
            let _ = DeleteObject(nopen.into());
        }
        SetTextColor(
            hdc,
            if selected {
                state.theme.accent_text
            } else if i as i32 == state.toolbar_hover {
                state.theme.text
            } else {
                state.theme.muted
            },
        );
        if b.btn == Btn::Delay {
            // The label and the caret are two independently hit-testable
            // zones, so they are drawn in their own sub-rects rather than as
            // one centered string.
            let mut label = b.label.clone();
            let mut label_rc = RECT {
                left: b.rect.left,
                top: b.rect.top,
                right: b.caret_rect.left,
                bottom: b.rect.bottom,
            };
            DrawTextW(
                hdc,
                &mut label,
                &mut label_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            let mut caret = wide("\u{25BE}");
            let mut caret_rc = b.caret_rect;
            DrawTextW(
                hdc,
                &mut caret,
                &mut caret_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else {
            let mut label = b.label.clone();
            let mut rc = b.rect;
            DrawTextW(
                hdc,
                &mut label,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
}

/// The delay list: one row per `crate::delay::CHOICES` value, opened by the
/// chip's caret or a right-click anywhere on the chip.
unsafe fn draw_delay_list(hdc: HDC, state: &State) {
    if !state.delay_list_open || state.delay_list.is_empty() {
        return;
    }
    let first = state.delay_list[0].0;
    let last = state.delay_list[state.delay_list.len() - 1].0;
    let panel = RECT {
        left: first.left,
        top: first.top,
        right: first.right,
        bottom: last.bottom,
    };
    let brush = CreateSolidBrush(state.theme.panel);
    let pen = CreatePen(PS_SOLID, 1, state.theme.chip_line);
    let old_brush = SelectObject(hdc, brush.into());
    let old_pen = SelectObject(hdc, pen.into());
    let _ = RoundRect(
        hdc,
        panel.left,
        panel.top,
        panel.right,
        panel.bottom,
        state.metrics.list_radius,
        state.metrics.list_radius,
    );
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    let _ = DeleteObject(brush.into());
    let _ = DeleteObject(pen.into());

    SelectObject(hdc, state.font.into());
    SetBkMode(hdc, TRANSPARENT);
    let current = crate::delay::sanitize(state.delay_secs);
    for (i, (rect, seconds)) in state.delay_list.iter().enumerate() {
        // The armed row gets the accent pair so it stays distinct from a
        // merely hovered row under High Contrast, where chip equals panel.
        let armed = *seconds == current;
        let highlighted = armed || i as i32 == state.delay_list_hover;
        if highlighted {
            let fill = if armed {
                state.theme.accent
            } else {
                state.theme.chip
            };
            let bg = CreateSolidBrush(fill);
            let nopen = CreatePen(PS_SOLID, 1, fill);
            let ob = SelectObject(hdc, bg.into());
            let op = SelectObject(hdc, nopen.into());
            let _ = RoundRect(
                hdc,
                rect.left + state.metrics.row_inset_x,
                rect.top + state.metrics.row_inset_y,
                rect.right - state.metrics.row_inset_x,
                rect.bottom - state.metrics.row_inset_y,
                state.metrics.row_radius,
                state.metrics.row_radius,
            );
            SelectObject(hdc, ob);
            SelectObject(hdc, op);
            let _ = DeleteObject(bg.into());
            let _ = DeleteObject(nopen.into());
        }
        SetTextColor(
            hdc,
            if armed {
                state.theme.accent_text
            } else {
                state.theme.text
            },
        );
        let mut label = wide(&format!("{seconds}s"));
        let mut rc = *rect;
        DrawTextW(
            hdc,
            &mut label,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn paint(hdc: HDC, state: &State) {
    let _ = BitBlt(
        hdc,
        0,
        0,
        state.width,
        state.height,
        Some(state.dim_dc),
        0,
        0,
        SRCCOPY,
    );

    let bright = |hdc: HDC, r: &RECT| {
        let (x, y) = (r.left.max(0), r.top.max(0));
        let (x1, y1) = (r.right.min(state.width), r.bottom.min(state.height));
        if x1 > x && y1 > y {
            let _ = BitBlt(
                hdc,
                x,
                y,
                x1 - x,
                y1 - y,
                Some(state.bright_dc),
                x,
                y,
                SRCCOPY,
            );
        }
    };

    if let (Some(start), Some(to)) = (state.pressed, state.drag_to) {
        let r = norm_rect(start, to);
        bright(hdc, &r);
        frame_rect(hdc, &r, 1, WHITE);
        // Size chip near the active corner.
        let label: Vec<u16> = format!(" {} \u{00d7} {} ", r.right - r.left, r.bottom - r.top)
            .encode_utf16()
            .collect();
        SetBkMode(hdc, OPAQUE);
        SetBkColor(hdc, state.theme.panel);
        SetTextColor(hdc, state.theme.text);
        let m = state.metrics;
        let (tx, ty) = (
            (to.x + m.readout_offset).min(state.width - m.readout_w),
            (to.y + m.readout_offset).min(state.height - m.readout_h),
        );
        let _ = TextOutW(hdc, tx, ty, &label);
        draw_loupe(hdc, state, to);
    } else if let Some(start) = state.pressed {
        // Pressed but not dragging yet: the loupe is for placing the first
        // corner.
        draw_loupe(hdc, state, start);
    } else if let Some(i) = state.hover {
        let r = state.windows[i].rect;
        bright(hdc, &r);
        frame_rect(hdc, &r, 2, state.theme.accent);
    }

    if state.pressed.is_none() {
        draw_toolbar(hdc, state);
        draw_delay_list(hdc, state);
    }
}

/// Toolbar button actions, shared by clicks and keyboard shortcuts.
unsafe fn press_button(hwnd: HWND, state: &mut State, btn: Btn) {
    match btn {
        Btn::Screen => {
            // The monitor under the cursor.
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let (x, y) = (pt.x - state.origin.x, pt.y - state.origin.y);
            let r = state
                .monitors
                .iter()
                .find(|r| in_rect(r, x, y))
                .copied()
                .unwrap_or(RECT {
                    left: 0,
                    top: 0,
                    right: state.width,
                    bottom: state.height,
                });
            let crop = image::imageops::crop_imm(
                &state.frozen,
                r.left.max(0) as u32,
                r.top.max(0) as u32,
                (r.right - r.left).max(1) as u32,
                (r.bottom - r.top).max(1) as u32,
            )
            .to_image();
            finish(hwnd, state, Some(Selection::Region(crop)));
        }
        Btn::Record => {
            // Arm recording: the next window click or region drag records
            // instead of capturing.
            state.recording = !state.recording;
            state.scrolling = false;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Btn::Scroll => {
            state.scrolling = !state.scrolling;
            state.recording = false;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        // Not a mode: the overlay has to leave the screen for the delay to be
        // worth anything, so this ends the overlay and lets the caller reopen.
        Btn::Delay => finish(hwnd, state, Some(Selection::Delay(state.delay_secs))),
        Btn::Close => finish(hwnd, state, None),
    }
}

unsafe fn finish(hwnd: HWND, state: &mut State, selection: Option<Selection>) {
    state.selection = Some(selection);
    let _ = DestroyWindow(hwnd);
}

/// Open the delay list against the chip, positioned from the chip's own rect
/// so it tracks whichever monitor the toolbar landed on. Prefers opening
/// downward; flips to open upward instead when the monitor the chip is on
/// does not have room below it for every row.
unsafe fn open_delay_list(hwnd: HWND, state: &mut State) {
    let Some(delay_btn) = state.buttons.iter().find(|b| b.btn == Btn::Delay) else {
        return;
    };
    let anchor = delay_btn.rect;
    let list_h = state.btn_h * crate::delay::CHOICES.len() as i32;
    // Falls back to the overlay's own bottom edge if the anchor's monitor
    // cannot be found, which is never tighter than a real monitor would be.
    let mon_bottom = state
        .monitors
        .iter()
        .find(|m| in_rect(m, anchor.left, anchor.top))
        .map_or(state.height, |m| m.bottom);
    let gap = state.metrics.list_gap;
    let open_below = anchor.bottom + gap + list_h <= mon_bottom;
    state.delay_list =
        delay_list_rects(anchor, state.btn_h, gap, &crate::delay::CHOICES, open_below);
    state.delay_list_open = true;
    state.delay_list_hover = -1;
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe fn close_delay_list(hwnd: HWND, state: &mut State) {
    if state.delay_list_open {
        state.delay_list_open = false;
        state.delay_list.clear();
        state.delay_list_hover = -1;
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            if let Some(state) = state_of(hwnd) {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if state.back.is_none() {
                    let mem = CreateCompatibleDC(Some(hdc));
                    let bmp = CreateCompatibleBitmap(hdc, state.width, state.height);
                    SelectObject(mem, bmp.into());
                    state.back = Some((mem, bmp));
                }
                let (mem, _) = state.back.unwrap();
                paint(mem, state);
                let _ = BitBlt(
                    hdc,
                    0,
                    0,
                    state.width,
                    state.height,
                    Some(mem),
                    0,
                    0,
                    SRCCOPY,
                );
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(state) = state_of(hwnd) {
                let pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                if state.delay_list_open {
                    let h = state
                        .delay_list
                        .iter()
                        .position(|(r, _)| in_rect(r, pt.x, pt.y))
                        .map(|i| i as i32)
                        .unwrap_or(-1);
                    if h != state.delay_list_hover {
                        state.delay_list_hover = h;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return LRESULT(0);
                }
                if let Some(start) = state.pressed {
                    if let Some(to) = state.drag_to {
                        let (start, to) =
                            drag_step(start, to, pt, space_held(), (state.width, state.height));
                        state.pressed = Some(start);
                        state.drag_to = Some(to);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    } else if (pt.x - start.x).abs() > DRAG_THRESHOLD
                        || (pt.y - start.y).abs() > DRAG_THRESHOLD
                    {
                        state.drag_to = Some(pt);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                } else if in_rect(&state.toolbar_rect, pt.x, pt.y) {
                    let th = state
                        .buttons
                        .iter()
                        .position(|b| in_rect(&b.rect, pt.x, pt.y))
                        .map(|i| i as i32)
                        .unwrap_or(-1);
                    if th != state.toolbar_hover || state.hover.is_some() {
                        state.toolbar_hover = th;
                        state.hover = None;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                } else {
                    let hover = state.windows.iter().position(|e| {
                        pt.x >= e.rect.left
                            && pt.x < e.rect.right
                            && pt.y >= e.rect.top
                            && pt.y < e.rect.bottom
                    });
                    if hover != state.hover || state.toolbar_hover != -1 {
                        state.hover = hover;
                        state.toolbar_hover = -1;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if let Some(state) = state_of(hwnd) {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let (x, y) = (pt.x - state.origin.x, pt.y - state.origin.y);
                let cursor = if in_rect(&state.toolbar_rect, x, y) {
                    LoadCursorW(None, IDC_ARROW)
                } else {
                    LoadCursorW(None, IDC_CROSS)
                };
                if let Ok(c) = cursor {
                    SetCursor(Some(c));
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            if let Some(state) = state_of(hwnd) {
                let pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                // The list is a popup on top of everything else: resolve
                // clicks against it first and never let them fall through to
                // a drag-select.
                if state.delay_list_open {
                    if let Some(&(_, seconds)) = state
                        .delay_list
                        .iter()
                        .find(|(r, _)| in_rect(r, pt.x, pt.y))
                    {
                        finish(hwnd, state, Some(Selection::Delay(seconds)));
                    } else {
                        // A caret click that lands here (missing every row)
                        // is what re-clicking the caret to close the list
                        // looks like — the caret itself is part of the
                        // toolbar, not the list. Suppress the matching
                        // WM_LBUTTONUP so it does not immediately reopen
                        // what this just closed.
                        let on_caret = state
                            .buttons
                            .iter()
                            .any(|b| b.btn == Btn::Delay && in_rect(&b.caret_rect, pt.x, pt.y));
                        close_delay_list(hwnd, state);
                        state.suppress_next_click = on_caret;
                    }
                    return LRESULT(0);
                }
                // Toolbar clicks act on button-up, never start a drag.
                if !in_rect(&state.toolbar_rect, pt.x, pt.y) {
                    state.pressed = Some(pt);
                    // Shows the loupe at the press.
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if let Some(state) = state_of(hwnd) {
                let pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                if state
                    .buttons
                    .iter()
                    .any(|b| b.btn == Btn::Delay && in_rect(&b.rect, pt.x, pt.y))
                {
                    open_delay_list(hwnd, state);
                } else if state.delay_list_open {
                    close_delay_list(hwnd, state);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(state) = state_of(hwnd) {
                let pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                if std::mem::take(&mut state.suppress_next_click) {
                    return LRESULT(0);
                }
                if state.pressed.is_none() {
                    if let Some(i) = state
                        .buttons
                        .iter()
                        .position(|b| in_rect(&b.rect, pt.x, pt.y))
                    {
                        let btn = state.buttons[i].btn;
                        if btn == Btn::Delay && in_rect(&state.buttons[i].caret_rect, pt.x, pt.y) {
                            open_delay_list(hwnd, state);
                        } else {
                            press_button(hwnd, state, btn);
                        }
                    }
                    return LRESULT(0);
                }
                match (state.pressed, state.drag_to) {
                    (Some(start), Some(to)) => {
                        let r = norm_rect(start, to);
                        if r.right - r.left >= 8 && r.bottom - r.top >= 8 {
                            if state.recording || state.scrolling {
                                // Local → virtual-screen for the recorder.
                                let v = RECT {
                                    left: r.left + state.origin.x,
                                    top: r.top + state.origin.y,
                                    right: r.right + state.origin.x,
                                    bottom: r.bottom + state.origin.y,
                                };
                                let mon = MonitorFromPoint(
                                    POINT {
                                        x: v.left,
                                        y: v.top,
                                    },
                                    MONITOR_DEFAULTTONEAREST,
                                );
                                let sel = if state.scrolling {
                                    Selection::ScrollRegion(
                                        v,
                                        mon,
                                        POINT {
                                            x: start.x + state.origin.x,
                                            y: start.y + state.origin.y,
                                        },
                                    )
                                } else {
                                    Selection::RecordRegion(v, mon)
                                };
                                finish(hwnd, state, Some(sel));
                                return LRESULT(0);
                            }
                            let crop = image::imageops::crop_imm(
                                &state.frozen,
                                r.left.max(0) as u32,
                                r.top.max(0) as u32,
                                (r.right - r.left) as u32,
                                (r.bottom - r.top) as u32,
                            )
                            .to_image();
                            finish(hwnd, state, Some(Selection::Region(crop)));
                        } else {
                            state.pressed = None;
                            state.drag_to = None;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    _ => {
                        if let Some(i) = state.hover {
                            if state.recording || state.scrolling {
                                let r = state.windows[i].rect;
                                let scrolling = state.scrolling;
                                let anchor = POINT {
                                    x: pt.x + state.origin.x,
                                    y: pt.y + state.origin.y,
                                };
                                let sel = match state.windows[i].hwnd {
                                    Some(t) if scrolling => Selection::ScrollWindow(t, anchor),
                                    Some(t) => Selection::RecordWindow(t),
                                    None => {
                                        let v = RECT {
                                            left: r.left + state.origin.x,
                                            top: r.top + state.origin.y,
                                            right: r.right + state.origin.x,
                                            bottom: r.bottom + state.origin.y,
                                        };
                                        let mon = MonitorFromPoint(
                                            POINT {
                                                x: v.left,
                                                y: v.top,
                                            },
                                            MONITOR_DEFAULTTONEAREST,
                                        );
                                        if scrolling {
                                            Selection::ScrollRegion(v, mon, anchor)
                                        } else {
                                            Selection::RecordRegion(v, mon)
                                        }
                                    }
                                };
                                finish(hwnd, state, Some(sel));
                                return LRESULT(0);
                            }
                            match state.windows[i].hwnd {
                                Some(target) => {
                                    // Always keep the freeze-frame crop. WGC is
                                    // preferred later for a clean window, but
                                    // hosted/layered surfaces (and anything
                                    // CreateForWindow rejects) must not error.
                                    let frozen = crop_frozen(&state.frozen, state.windows[i].rect);
                                    let delayed = state.delayed;
                                    finish(
                                        hwnd,
                                        state,
                                        Some(Selection::Window {
                                            hwnd: target,
                                            frozen,
                                            delayed,
                                        }),
                                    )
                                }
                                None => {
                                    // Shell surface or bare desktop: crop the
                                    // frozen image — exactly what was on screen.
                                    let crop = crop_frozen(&state.frozen, state.windows[i].rect);
                                    finish(hwnd, state, Some(Selection::Region(crop)));
                                }
                            }
                        } else {
                            state.pressed = None;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(state) = state_of(hwnd) {
                let key = wparam.0 as u16;
                if state.delay_list_open && key == VK_ESCAPE.0 {
                    close_delay_list(hwnd, state);
                    return LRESULT(0);
                }
                // Any other key acts on the overlay proper, so a stale open
                // list (left over from a right-click before a shortcut) must
                // not linger on top of it.
                close_delay_list(hwnd, state);
                if key == VK_ESCAPE.0 && state.pressed.is_some() {
                    // A misplaced drag costs the drag, not the whole capture
                    // and its freeze. The next Esc closes.
                    state.pressed = None;
                    state.drag_to = None;
                    state.suppress_next_click = true;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else if key == VK_ESCAPE.0 {
                    finish(hwnd, state, None);
                } else if let Some(button) = shortcut_button(key) {
                    press_button(hwnd, state, button);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let raw = hwnd.0 as isize;
            let _ = OVERLAY_KEY_TARGET.compare_exchange(raw, 0, Ordering::SeqCst, Ordering::SeqCst);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct EnumState {
    monitor_rect: RECT,
    our_pid: u32,
    /// (hwnd, rect, is_shell_surface) — shell surfaces get frozen-crop
    /// capture instead of WGC.
    list: Vec<(HWND, RECT, bool)>,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);

    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return true.into();
    }
    // Click-through overlay windows are not real capture targets. Treating
    // their DWM bounds as ordinary windows can select a transparent GPU
    // helper surface instead of the app beneath it (MuMuPlayer's Qt
    // ToolSaveBits window is one example), producing a black recording with
    // only the hardware cursor visible.
    let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if exstyle & WS_EX_TRANSPARENT.0 != 0 {
        return true.into();
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let mut cls_buf = [0u16; 64];
    let n = GetClassNameW(hwnd, &mut cls_buf);
    let cls = String::from_utf16_lossy(&cls_buf[..n.max(0) as usize]);
    // Of our own windows, visible UI (strip, tweak, settings) is a valid
    // target as a frozen crop — users reshoot to capture our UI itself.
    let ours = pid == state.our_pid;
    if ours
        && !matches!(
            cls.as_str(),
            "matteshot_picker" | "matteshot_tweak" | "matteshot_settings"
        )
    {
        return true.into();
    }
    // The desktop layer spans all monitors and hit-tests as a giant
    // catch-all window; it must never be a target.
    if cls == "Progman" || cls == "WorkerW" {
        return true.into();
    }
    // Taskbars have no title but are legitimate targets. Shell surfaces and
    // our strip capture as frozen crops rather than WGC.
    let is_shell_surface = ours || cls == "Shell_TrayWnd" || cls == "Shell_SecondaryTrayWnd";
    if !is_shell_surface && GetWindowTextLengthW(hwnd) == 0 {
        return true.into();
    }
    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return true.into();
    }
    let mut rect = RECT::default();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut rect as *mut RECT as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_err()
    {
        return true.into();
    }
    let m = &state.monitor_rect;
    if rect.right <= m.left || rect.left >= m.right || rect.bottom <= m.top || rect.top >= m.bottom
    {
        return true.into();
    }
    state.list.push((hwnd, rect, is_shell_surface));
    true.into()
}

struct MonitorEntry {
    hmon: HMONITOR,
    /// Virtual-screen coordinates.
    rect: RECT,
}

unsafe extern "system" fn mon_enum(
    hmon: HMONITOR,
    _hdc: HDC,
    _rc: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    let list = &mut *(lparam.0 as *mut Vec<MonitorEntry>);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmon, &mut mi).as_bool() {
        list.push(MonitorEntry {
            hmon,
            rect: mi.rcMonitor,
        });
    }
    true.into()
}

fn monitors() -> Result<Vec<MonitorEntry>> {
    let mut monitors = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_enum),
            LPARAM(&mut monitors as *mut Vec<MonitorEntry> as isize),
        );
    }
    if monitors.is_empty() {
        anyhow::bail!("no monitors found");
    }
    Ok(monitors)
}

fn virtual_rect(monitors: &[MonitorEntry]) -> RECT {
    RECT {
        left: monitors
            .iter()
            .map(|monitor| monitor.rect.left)
            .min()
            .unwrap(),
        top: monitors
            .iter()
            .map(|monitor| monitor.rect.top)
            .min()
            .unwrap(),
        right: monitors
            .iter()
            .map(|monitor| monitor.rect.right)
            .max()
            .unwrap(),
        bottom: monitors
            .iter()
            .map(|monitor| monitor.rect.bottom)
            .max()
            .unwrap(),
    }
}

fn freeze_monitors(monitors: &[MonitorEntry], bounds: RECT, batched: bool) -> Result<RgbaImage> {
    let captures = if batched {
        let handles: Vec<HMONITOR> = monitors.iter().map(|monitor| monitor.hmon).collect();
        crate::capture::capture_monitors(&handles).context("freeze monitors")?
    } else {
        monitors
            .iter()
            .map(|monitor| crate::capture::capture_monitor(monitor.hmon))
            .collect::<Result<Vec<_>>>()
            .context("freeze monitors sequentially")?
    };
    let mut frozen = RgbaImage::new(
        (bounds.right - bounds.left) as u32,
        (bounds.bottom - bounds.top) as u32,
    );
    for (monitor, image) in monitors.iter().zip(captures) {
        use image::GenericImage;
        let _ = frozen.copy_from(
            &image,
            (monitor.rect.left - bounds.left) as u32,
            (monitor.rect.top - bounds.top) as u32,
        );
    }
    Ok(frozen)
}

/// Headless timing rig for the expensive part of overlay startup. It captures
/// the real desktop and builds both GDI layers, but never opens a window,
/// changes focus, touches the clipboard, or injects input.
pub fn benchmark_freeze(batched: bool) -> Result<()> {
    let monitors = monitors()?;
    let bounds = virtual_rect(&monitors);
    crate::capture::warmup();
    let started = std::time::Instant::now();
    let frozen = freeze_monitors(&monitors, bounds, batched)?;
    let freeze_elapsed = started.elapsed();
    unsafe {
        let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
        let (dim_dc, dim_bmp, bright_dc, bright_bmp) = make_layers(screen_dc, &frozen);
        windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
        let layer_elapsed = started.elapsed() - freeze_elapsed;
        let _ = DeleteDC(dim_dc);
        let _ = DeleteDC(bright_dc);
        let _ = DeleteObject(dim_bmp.into());
        let _ = DeleteObject(bright_bmp.into());
        eprintln!(
            "overlay bench {}: {} monitor(s), {}x{}, freeze {:?}, layers {:?}, total {:?}",
            if batched { "batched" } else { "sequential" },
            monitors.len(),
            frozen.width(),
            frozen.height(),
            freeze_elapsed,
            layer_elapsed,
            started.elapsed()
        );
    }
    Ok(())
}

/// Run the overlay across every monitor. The freeze happens here, so
/// whatever is on screen at call time (including a live picker strip) is
/// snippable as a region. Returns the selection and the monitor to anchor
/// follow-up UI on, or None if cancelled.
/// Open the capture overlay. `delayed` marks this as the reopen after a
/// countdown, which only changes how the toolbar reads. `delay_secs` labels
/// the delay chip and is passed in rather than read here: opening the overlay
/// is a timed path (freeze_ms is measured in the log) and `Config::load` is
/// file I/O under a lock.
pub fn select(delayed: bool, delay_secs: u32) -> Result<Option<(Selection, HMONITOR)>> {
    let mons = monitors()?;

    // Virtual-screen bounding box.
    let mrect = virtual_rect(&mons);
    let (vleft, vtop, vright, vbottom) = (mrect.left, mrect.top, mrect.right, mrect.bottom);
    let (mw, mh) = (vright - vleft, vbottom - vtop);

    // Noted before the freeze, while it is still the thing the user is looking
    // at. A shell flyout lives in a z-band above anything this process can
    // create, so it has to be handled explicitly on both counts below.
    let flyout = crate::window::shell_flyout();

    // Freeze every monitor into one combined image; gaps stay black.
    let t0 = std::time::Instant::now();
    let frozen = freeze_monitors(&mons, mrect, true)?;
    let t_freeze = t0.elapsed();

    // The freeze now holds the flyout's pixels, so the live one can go. Left
    // up it would render over the overlay and keep the hit test: the crosshair
    // reverts to an arrow and drags land on a panel that is still scrolling
    // and dismissing under the cursor, instead of on the frozen copy.
    if let Some(flyout) = &flyout {
        let dismissed = crate::window::dismiss_shell_flyout(flyout);
        crate::diagnostics::log(&format!(
            "overlay dismissed shell flyout ok={dismissed} elapsed_ms={}",
            t0.elapsed().as_millis()
        ));
    }

    // Local (overlay-relative) monitor rects, for Screen/desktop targets.
    let local_monitors: Vec<RECT> = mons
        .iter()
        .map(|m| RECT {
            left: m.rect.left - vleft,
            top: m.rect.top - vtop,
            right: m.rect.right - vleft,
            bottom: m.rect.bottom - vtop,
        })
        .collect();

    // Window list in z-order, converted to overlay-local coordinates.
    let mut enum_state = EnumState {
        monitor_rect: mrect,
        our_pid: std::process::id(),
        list: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut enum_state as *mut EnumState as isize),
        );
    }
    let mut windows: Vec<WinEntry> = enum_state
        .list
        .into_iter()
        .map(|(hwnd, r, is_shell)| WinEntry {
            hwnd: if is_shell { None } else { Some(hwnd) },
            rect: clamp_to_overlay(r, mrect, mw, mh),
        })
        .collect();
    // A shell flyout never comes back from EnumWindows, so Window mode can
    // only offer one if it is added by hand — at the top of the z-order, which
    // is where it was drawn. Captured as a frozen crop because the live window
    // is gone by the time anything is clicked.
    //
    // Added even when the dismissal timed out. It costs nothing if the flyout
    // really is still up, because it is then covering that rect and taking
    // those clicks itself; and if it closes a moment after the cap, this is
    // what makes the freeze underneath clickable. Leaving it out would instead
    // highlight whichever window happens to sit behind the flyout in the list.
    if let Some(flyout) = &flyout {
        let rect = clamp_to_overlay(flyout.rect, mrect, mw, mh);
        if rect.right > rect.left && rect.bottom > rect.top {
            windows.insert(0, WinEntry { hwnd: None, rect });
        }
    }
    // Bottom of z-order: clicking bare desktop captures that monitor.
    for r in &local_monitors {
        windows.push(WinEntry {
            hwnd: None,
            rect: *r,
        });
    }

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            lpszClassName: w!("matteshot_overlay"),
            ..Default::default()
        };
        RegisterClassW(&class);

        // Layers are created against the screen DC before the window exists.
        let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
        let (dim_dc, dim_bmp, bright_dc, bright_bmp) = make_layers(screen_dc, &frozen);

        // Toolbar lives on the monitor the cursor is on, and is measured in
        // that monitor's scale.
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let metrics = toolbar_metrics(crate::dpi::scale_for_point(cursor));

        let font = CreateFontW(
            -metrics.font_px,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0),
            windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            FF_DONTCARE.0 as u32,
            w!("Segoe UI"),
        );

        // Toolbar layout, measured with the real font.
        let old_font = SelectObject(screen_dc, font.into());
        // The row is actions, not only modes: Close already lives here, and
        // "capture after Ns" belongs beside it.
        let delay_label = format!("\u{23F1} {}s", crate::delay::sanitize(delay_secs));
        let specs: [(&str, Btn); 5] = [
            ("Screen", Btn::Screen),
            ("\u{25CF} Record", Btn::Record),
            ("\u{2193} Scroll", Btn::Scroll),
            (delay_label.as_str(), Btn::Delay),
            ("\u{2715}", Btn::Close),
        ];
        let (btn_pad, btn_gap, pill_pad) = (metrics.btn_pad, metrics.btn_gap, metrics.pill_pad);
        // Sized against "10s", the widest choice, rather than whatever is
        // currently armed — otherwise the chip (and every button after it)
        // would shift width between captures as the delay changes.
        let delay_measure_label = wide("\u{23F1} 10s");
        let mut sizes = Vec::new();
        let mut text_h = 0;
        for (label, btn) in &specs {
            let mut t = if *btn == Btn::Delay {
                delay_measure_label.clone()
            } else {
                wide(label)
            };
            let mut rc = RECT::default();
            DrawTextW(screen_dc, &mut t, &mut rc, DT_CALCRECT | DT_SINGLELINE);
            let mut w = rc.right - rc.left + btn_pad * 2;
            if *btn == Btn::Delay {
                w += metrics.caret_w;
            }
            sizes.push(w);
            text_h = text_h.max(rc.bottom - rc.top);
        }
        SelectObject(screen_dc, old_font);
        windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);

        let btn_h = text_h + metrics.btn_extra_h;
        let total_w: i32 =
            sizes.iter().sum::<i32>() + btn_gap * (specs.len() as i32 - 1) + pill_pad * 2;
        let (cx, cy) = (cursor.x - vleft, cursor.y - vtop);
        let cur_mon = local_monitors
            .iter()
            .find(|r| in_rect(r, cx, cy))
            .copied()
            .unwrap_or(local_monitors[0]);
        let pill_left = cur_mon.left + (cur_mon.right - cur_mon.left - total_w) / 2;
        let pill_top = cur_mon.top + metrics.top_offset;
        let toolbar_rect = RECT {
            left: pill_left,
            top: pill_top,
            right: pill_left + total_w,
            bottom: pill_top + btn_h + pill_pad * 2,
        };
        let mut buttons = Vec::new();
        let mut bx = pill_left + pill_pad;
        for ((label, btn), w) in specs.iter().zip(&sizes) {
            let rect = RECT {
                left: bx,
                top: pill_top + pill_pad,
                right: bx + w,
                bottom: pill_top + pill_pad + btn_h,
            };
            let caret_rect = if *btn == Btn::Delay {
                delay_caret_rect(rect, metrics.caret_w)
            } else {
                RECT::default()
            };
            buttons.push(Button {
                rect,
                btn: *btn,
                label: wide(label),
                caret_rect,
            });
            bx += w + btn_gap;
        }

        let mut state = Box::new(State {
            delayed,
            frozen,
            dim_dc,
            bright_dc,
            dim_bmp,
            bright_bmp,
            width: mw,
            height: mh,
            windows,
            hover: None,
            pressed: None,
            drag_to: None,
            selection: None,
            back: None,
            font,
            buttons,
            toolbar_rect,
            toolbar_hover: -1,
            origin: POINT {
                x: mrect.left,
                y: mrect.top,
            },
            monitors: local_monitors,
            theme: crate::theme::current(),
            recording: false,
            scrolling: false,
            delay_secs: crate::delay::sanitize(delay_secs),
            btn_h,
            metrics,
            delay_list_open: false,
            delay_list: Vec::new(),
            delay_list_hover: -1,
            suppress_next_click: false,
        });
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("matteshot_overlay"),
            w!("matteshot overlay"),
            WS_POPUP | WS_VISIBLE,
            mrect.left,
            mrect.top,
            mw,
            mh,
            None,
            None,
            Some(hinstance.into()),
            Some(&mut *state as *mut State as *const _),
        )?;
        OVERLAY_KEY_TARGET.store(hwnd.0 as isize, Ordering::SeqCst);
        OVERLAY_KEYS_DOWN.store(0, Ordering::SeqCst);
        store_swallowed([0; 4]);
        let keyboard_hook = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(overlay_keyboard_hook),
            Some(HINSTANCE(hinstance.0)),
            0,
        )
        .ok();
        if keyboard_hook.is_none() {
            crate::diagnostics::log("overlay keyboard guard unavailable");
        }
        // SetWindowPos can activate a newly shown topmost window even when a
        // preceding tray menu caused SetForegroundWindow permission to lapse.
        // The keyboard guard above remains the reliable fallback.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        let visible_elapsed = t0.elapsed();
        eprintln!("timing: overlay visible — freeze {t_freeze:?}, total {visible_elapsed:?}");
        crate::diagnostics::log(&format!(
            "overlay visible freeze_ms={} total_ms={}",
            t_freeze.as_millis(),
            visible_elapsed.as_millis()
        ));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        OVERLAY_KEY_TARGET.store(0, Ordering::SeqCst);
        OVERLAY_KEYS_DOWN.store(0, Ordering::SeqCst);
        store_swallowed([0; 4]);
        if let Some(hook) = keyboard_hook {
            let _ = UnhookWindowsHookEx(hook);
        }

        let _ = DeleteDC(state.dim_dc);
        let _ = DeleteDC(state.bright_dc);
        let _ = DeleteObject(state.dim_bmp.into());
        let _ = DeleteObject(state.bright_bmp.into());
        if let Some((mem, bmp)) = state.back.take() {
            let _ = DeleteDC(mem);
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteObject(state.font.into());

        // Anchor follow-up UI (the picker) on the monitor the cursor ended on.
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let anchor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);

        Ok(state.selection.take().flatten().map(|sel| (sel, anchor)))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_to_overlay, delay_caret_rect, delay_list_rects, key_verdict, shortcut_bit,
        shortcut_button, toolbar_metrics, write_overlay_layers, Btn, KeyVerdict, RECT,
    };

    #[test]
    fn the_toolbar_keeps_its_design_size_at_100_percent() {
        let m = toolbar_metrics(1.0);
        assert_eq!(
            (m.font_px, m.btn_pad, m.btn_gap, m.pill_pad, m.caret_w),
            (15, 16, 6, 9, 22)
        );
        assert_eq!((m.btn_extra_h, m.top_offset, m.list_gap), (12, 26, 6));
        assert_eq!(
            (m.pill_radius, m.btn_radius, m.list_radius, m.row_radius),
            (20, 12, 10, 8)
        );
        assert_eq!((m.readout_offset, m.readout_w, m.readout_h), (14, 90, 24));
    }

    #[test]
    fn the_toolbar_grows_with_the_monitor_scale() {
        // The process is per-monitor aware, so nothing scales this for us:
        // at raw pixels a 200% display drew the toolbar at half size.
        let (base, double) = (toolbar_metrics(1.0), toolbar_metrics(2.0));
        assert_eq!(double.font_px, base.font_px * 2);
        assert_eq!(double.btn_pad, base.btn_pad * 2);
        assert_eq!(double.btn_gap, base.btn_gap * 2);
        assert_eq!(double.pill_pad, base.pill_pad * 2);
        assert_eq!(double.caret_w, base.caret_w * 2);
        assert_eq!(double.btn_extra_h, base.btn_extra_h * 2);
        assert_eq!(double.top_offset, base.top_offset * 2);
        assert_eq!(double.list_gap, base.list_gap * 2);
        assert_eq!(double.readout_w, base.readout_w * 2);
        let mid = toolbar_metrics(1.5);
        assert_eq!((mid.font_px, mid.btn_pad, mid.caret_w), (23, 24, 33));
    }

    const VK_ALT: u32 = 0x12;
    const VK_LWIN: u32 = 0x5B;
    const VK_S: u32 = 0x53;

    #[test]
    fn a_modifier_held_before_the_overlay_opened_is_released_to_windows() {
        // Alt+PrtScn, Win+PrtScn: Windows saw the modifier go down. If the
        // guard ate its release the key would stay logically down and the
        // next letter typed would run a Win or Alt shortcut.
        for vk in [VK_ALT, VK_LWIN, 0x11, 0x10, 0xA4, 0x5C] {
            let mut swallowed = [0u64; 4];
            assert_eq!(
                key_verdict(&mut swallowed, vk, true, true),
                KeyVerdict::Pass,
                "vk {vk:#x}"
            );
            assert_eq!(swallowed, [0u64; 4]);
        }
    }

    #[test]
    fn auto_repeat_of_a_key_held_before_the_overlay_never_claims_its_release() {
        // Holding Alt keeps sending key-downs. Windows already has the key
        // down, so those repeats are not ours and neither is the release.
        let mut swallowed = [0u64; 4];
        for _ in 0..5 {
            assert_eq!(
                key_verdict(&mut swallowed, VK_ALT, false, true),
                KeyVerdict::Pass
            );
        }
        assert_eq!(swallowed, [0u64; 4]);
        assert_eq!(
            key_verdict(&mut swallowed, VK_ALT, true, true),
            KeyVerdict::Pass
        );
    }

    #[test]
    fn a_key_pressed_while_the_overlay_is_open_is_swallowed_with_its_release() {
        // The overlay is modal: a fresh press must not reach the app behind
        // it, and neither must the release, or that app sees a stray key-up.
        let mut swallowed = [0u64; 4];
        assert_eq!(
            key_verdict(&mut swallowed, VK_S, false, false),
            KeyVerdict::Swallow
        );
        // Windows never saw the press, so its repeats still report "up".
        assert_eq!(
            key_verdict(&mut swallowed, VK_S, false, false),
            KeyVerdict::Swallow
        );
        assert_eq!(
            key_verdict(&mut swallowed, VK_S, true, false),
            KeyVerdict::Swallow
        );
        // The release is consumed exactly once.
        assert_eq!(swallowed, [0u64; 4]);
        assert_eq!(
            key_verdict(&mut swallowed, VK_S, true, false),
            KeyVerdict::Pass
        );
    }

    #[test]
    fn a_held_key_released_and_pressed_again_becomes_the_overlays() {
        let mut swallowed = [0u64; 4];
        assert_eq!(
            key_verdict(&mut swallowed, VK_LWIN, true, true),
            KeyVerdict::Pass
        );
        assert_eq!(
            key_verdict(&mut swallowed, VK_LWIN, false, false),
            KeyVerdict::Swallow
        );
        assert_eq!(
            key_verdict(&mut swallowed, VK_LWIN, true, false),
            KeyVerdict::Swallow
        );
    }

    #[test]
    fn keys_are_tracked_independently_across_the_whole_virtual_key_range() {
        let mut swallowed = [0u64; 4];
        for vk in [0x08u32, 0x41, 0x7B, 0xBE, 0xFE] {
            assert_eq!(
                key_verdict(&mut swallowed, vk, false, false),
                KeyVerdict::Swallow
            );
        }
        // An unrelated key's release is not ours just because others are.
        assert_eq!(
            key_verdict(&mut swallowed, VK_ALT, true, true),
            KeyVerdict::Pass
        );
        for vk in [0x08u32, 0x41, 0x7B, 0xBE, 0xFE] {
            assert_eq!(
                key_verdict(&mut swallowed, vk, true, false),
                KeyVerdict::Swallow,
                "vk {vk:#x}"
            );
        }
        assert_eq!(swallowed, [0u64; 4]);
        // Out-of-range codes are never claimed.
        assert_eq!(
            key_verdict(&mut swallowed, 0x100, false, false),
            KeyVerdict::Pass
        );
        assert_eq!(swallowed, [0u64; 4]);
    }

    #[test]
    fn window_rects_land_in_overlay_space_and_never_escape_it() {
        // A virtual screen whose origin is not (0,0) — the case a left-hand
        // second monitor creates, and the one an unclamped subtraction gets
        // wrong.
        let bounds = RECT {
            left: -1920,
            top: -200,
            right: 2560,
            bottom: 1440,
        };
        let (w, h) = (bounds.right - bounds.left, bounds.bottom - bounds.top);

        let inside = clamp_to_overlay(
            RECT {
                left: -1000,
                top: 100,
                right: -200,
                bottom: 700,
            },
            bounds,
            w,
            h,
        );
        assert_eq!(
            inside,
            RECT {
                left: 920,
                top: 300,
                right: 1720,
                bottom: 900
            }
        );

        // A flyout flush against the screen edges must clip, not overflow the
        // freeze frame it will be cropped out of.
        let edge = clamp_to_overlay(
            RECT {
                left: -3000,
                top: -500,
                right: 4000,
                bottom: 2000,
            },
            bounds,
            w,
            h,
        );
        assert_eq!(
            edge,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h
            }
        );

        // Rects that miss the overlay entirely collapse to an empty edge
        // rather than coming back inverted, on every side.
        for outside in [
            RECT {
                left: -5000,
                top: 100,
                right: -4000,
                bottom: 700,
            },
            RECT {
                left: 5000,
                top: 100,
                right: 6000,
                bottom: 700,
            },
            RECT {
                left: -1000,
                top: -3000,
                right: -200,
                bottom: -2000,
            },
            RECT {
                left: -1000,
                top: 3000,
                right: -200,
                bottom: 4000,
            },
        ] {
            let clipped = clamp_to_overlay(outside, bounds, w, h);
            assert!(
                clipped.left >= 0 && clipped.top >= 0,
                "{clipped:?} escaped the overlay origin"
            );
            assert!(
                clipped.right <= w && clipped.bottom <= h,
                "{clipped:?} escaped the overlay extent"
            );
            assert!(
                clipped.right >= clipped.left && clipped.bottom >= clipped.top,
                "{clipped:?} is inverted"
            );
        }
    }

    #[test]
    fn frozen_overlay_shortcuts_map_to_the_visible_toolbar() {
        // W and R were Window and Region modes, which did nothing a hover
        // or a drag does not already do.
        assert!(shortcut_button(0x57).is_none());
        assert!(shortcut_button(0x52).is_none());
        assert!(matches!(shortcut_button(0x46), Some(Btn::Screen)));
        assert!(matches!(shortcut_button(0x56), Some(Btn::Record)));
        assert!(matches!(shortcut_button(0x53), Some(Btn::Scroll)));
        assert!(shortcut_button(0x41).is_none());
        assert!(shortcut_bit(0x1B).is_some());
        assert!(shortcut_bit(0x56).is_some());
        assert!(shortcut_bit(0x41).is_none());
        // D has to be in both tables. shortcut_button alone only works once
        // the overlay owns the foreground; shortcut_bit is what carries it
        // through the low-level hook when it does not, which is the case the
        // hook exists for.
        assert!(
            shortcut_bit(0x44).is_some(),
            "D missing from the keyboard hook"
        );
        assert!(matches!(shortcut_button(0x44), Some(Btn::Delay)));
        // Every shortcut_button key must also pass the hook, or it silently
        // works only some of the time.
        for vk in [0x46u16, 0x56, 0x53, 0x44] {
            assert!(
                shortcut_button(vk).is_some() && shortcut_bit(vk as u32).is_some(),
                "vk {vk:#04x} is not in both shortcut tables"
            );
        }
    }

    #[test]
    fn overlay_layers_convert_rgba_to_dim_and_bright_bgra_together() {
        let source = [100, 150, 200, 17, 255, 10, 0, 99];
        let mut dim = [0; 8];
        let mut bright = [0; 8];

        write_overlay_layers(&source, &mut dim, &mut bright, 0.42);

        assert_eq!(dim, [84, 62, 42, 255, 0, 4, 107, 255]);
        assert_eq!(bright, [200, 150, 100, 255, 0, 10, 255, 255]);
    }

    #[test]
    fn delay_caret_sits_on_the_trailing_edge_without_consuming_the_whole_chip() {
        let button = RECT {
            left: 10,
            top: 0,
            right: 100,
            bottom: 24,
        };
        let caret = delay_caret_rect(button, 22);
        assert_eq!(caret.right, button.right);
        assert_eq!(caret.left, button.right - 22);
        assert!(caret.left > button.left, "caret ate the whole chip");
        assert_eq!(caret.top, button.top);
        assert_eq!(caret.bottom, button.bottom);
    }

    #[test]
    fn delay_list_rows_stack_below_the_chip_without_overlap_or_gaps() {
        let anchor = RECT {
            left: 100,
            top: 50,
            right: 160,
            bottom: 80,
        };
        let items = delay_list_rects(anchor, 24, 6, &crate::delay::CHOICES, true);

        assert_eq!(items.len(), crate::delay::CHOICES.len());
        assert!(
            items[0].0.top > anchor.bottom,
            "list must not overlap the chip"
        );
        for pair in items.windows(2) {
            assert_eq!(
                pair[0].0.bottom, pair[1].0.top,
                "rows must not overlap or leave gaps"
            );
        }
        assert!(
            items
                .iter()
                .all(|(r, _)| r.left == anchor.left && r.right == anchor.right),
            "rows must align with the chip"
        );
        let values: Vec<u32> = items.iter().map(|(_, s)| *s).collect();
        assert_eq!(values, crate::delay::CHOICES.to_vec());
    }

    #[test]
    fn delay_list_rows_stack_above_the_chip_when_told_to_open_upward() {
        let anchor = RECT {
            left: 100,
            top: 50,
            right: 160,
            bottom: 80,
        };
        let items = delay_list_rects(anchor, 24, 6, &crate::delay::CHOICES, false);

        assert_eq!(items.len(), crate::delay::CHOICES.len());
        assert!(
            items.last().unwrap().0.bottom < anchor.top,
            "list must not overlap the chip"
        );
        for pair in items.windows(2) {
            assert_eq!(
                pair[0].0.bottom, pair[1].0.top,
                "rows must not overlap or leave gaps"
            );
        }
        // Same reading order regardless of direction: the first choice is
        // still the topmost row, it is just higher up the screen.
        let values: Vec<u32> = items.iter().map(|(_, s)| *s).collect();
        assert_eq!(values, crate::delay::CHOICES.to_vec());
    }
}

#[cfg(test)]
mod drag_tests {
    use super::{drag_step, loupe_origin, shortcut_bit, SPACE_BIT};
    use windows::Win32::Foundation::POINT;

    fn p(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn without_space_the_far_corner_follows_the_cursor() {
        let (start, to) = drag_step(p(10, 10), p(50, 40), p(70, 90), false, (1920, 1080));
        assert_eq!((start, to), (p(10, 10), p(70, 90)));
    }

    #[test]
    fn with_space_the_whole_selection_moves() {
        let (start, to) = drag_step(p(10, 10), p(50, 40), p(80, 60), true, (1920, 1080));
        assert_eq!((start, to), (p(40, 30), p(80, 60)));
    }

    #[test]
    fn a_moved_selection_stays_on_the_overlay() {
        // Pushed past the top-left.
        let (start, to) = drag_step(p(10, 10), p(50, 40), p(-500, -500), true, (1920, 1080));
        assert_eq!((start, to), (p(0, 0), p(40, 30)));
        // And past the bottom-right, whichever corner is the anchor.
        let (start, to) = drag_step(
            p(1900, 1070),
            p(1850, 1000),
            p(4000, 4000),
            true,
            (1920, 1080),
        );
        assert_eq!((start, to), (p(1920, 1080), p(1870, 1010)));
    }

    #[test]
    fn the_loupe_sits_below_right_and_flips_at_the_edges() {
        let bounds = (1920, 1080);
        assert_eq!(loupe_origin(p(100, 100), 120, 14, 31, bounds), p(114, 145));
        // Near the right edge it goes left of the cursor.
        assert_eq!(
            loupe_origin(p(1880, 100), 120, 14, 31, bounds).x,
            1880 - 14 - 120
        );
        // Near the bottom it goes above.
        assert_eq!(
            loupe_origin(p(100, 1000), 120, 14, 31, bounds).y,
            1000 - 14 - 120
        );
        // Never off the overlay.
        let corner = loupe_origin(p(5, 5), 120, 14, 31, (100, 100));
        assert_eq!(corner, p(0, 0));
    }

    #[test]
    fn space_reaches_the_overlay_through_the_keyboard_guard() {
        assert_eq!(shortcut_bit(0x20), Some(SPACE_BIT));
        // Its bit is not one a shortcut already uses.
        for vk in [0x1Bu32, 0x46, 0x56, 0x53, 0x44] {
            assert_ne!(shortcut_bit(vk), Some(SPACE_BIT));
        }
    }
}
