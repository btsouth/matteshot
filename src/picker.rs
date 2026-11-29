//! Native contact-strip picker: a borderless topmost window showing the
//! styled variants. Click / 1-7 / arrows+Enter chooses, T opens the tweak
//! editor, Esc keeps the auto-copy and Del throws the capture away. Plain Win32 + GDI, double-buffered.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use image::RgbaImage;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetDC, GetMonitorInfoW, GetTextExtentPoint32W, InvalidateRect, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, SetWindowRgn, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
    FF_DONTCARE, HDC, HFONT, HMONITOR, MONITORINFO, PAINTSTRUCT, SIZE, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_DELETE, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SNAPSHOT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, TranslateMessage, CREATESTRUCTW, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MSG, WA_INACTIVE, WM_ACTIVATE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_HOTKEY, WM_USER};

/// Strip measurements in device pixels for one monitor scale.
///
/// The process is per-monitor DPI aware, so Windows scales nothing for it.
/// As raw pixels the thumbnails, labels and hint line were half their
/// intended size on a 200% display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Metrics {
    margin: i32,
    gap: i32,
    thumb_h: i32,
    label_h: i32,
    hint_h: i32,
    /// Gap between the strip and the bottom of the work area.
    bottom_inset: i32,
    /// Space between the hint line and the strip's bottom edge.
    hint_pad: i32,
    /// Room kept clear of the work area's edges.
    edge: i32,
    /// Hover outline: distance from the thumb and thickness.
    outline_offset: i32,
    outline: i32,
    font_px: i32,
    font_small_px: i32,
    corner: i32,
}

fn metrics(scale: f32) -> Metrics {
    let sc = |value: i32| crate::dpi::px(value, scale);
    Metrics {
        margin: sc(16),
        gap: sc(12),
        thumb_h: sc(168),
        label_h: sc(22),
        hint_h: sc(20),
        bottom_inset: sc(28),
        hint_pad: sc(4),
        edge: sc(8),
        outline_offset: sc(3),
        outline: sc(2),
        font_px: sc(14),
        font_small_px: sc(12),
        corner: sc(16),
    }
}
/// Above this mean aspect a side-by-side strip cannot stay legible (a taskbar
/// grab is ~20:1), so the variants stack instead.
const STACK_ASPECT: f32 = 3.0;
/// Posted to the strip when the resident PrtScn hotkey fires mid-pick.
const WM_RETAKE: u32 = WM_USER + 41;

/// Polls the auto-copy slot so the hint can leave "copying…" after the worker lands.
const AUTO_COPY_TIMER: usize = 1;
const AUTO_COPY_TIMER_MS: u32 = 50;

/// Checkmark the strip may paint only after auto-copy has landed (SBS-905).
const COPIED_MARK: &str = "\u{2713} copied";
const HINT_ACTIONS: &str = "1\u{2013}7 or click to switch   \u{00b7}   T tweak   \u{00b7}   S share   \u{00b7}   C copy text   \u{00b7}   P pin   \u{00b7}   PrtScn snip again   \u{00b7}   Esc keep   \u{00b7}   Del discard";
const HINT_ACTIONS_WITHOUT_SHARE: &str = "1\u{2013}7 or click to switch   \u{00b7}   T tweak   \u{00b7}   C copy text   \u{00b7}   P pin   \u{00b7}   PrtScn snip again   \u{00b7}   Esc keep   \u{00b7}   Del discard";

/// Outcome of the background auto-copy that starts when the picker opens.
///
/// Pending is its own state: the write has not landed, so the strip must not
/// paint ✓ copied. Failed is not Pending — the user should see that it did
/// not land (SBS-905).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCopyHint {
    Pending = 0,
    Succeeded = 1,
    Failed = 2,
}

/// Shared slot the auto-copy worker writes and the picker paints.
///
/// The slot is an atomic only — it does not hold an HWND. The picker polls
/// it from a window-owned timer so a late worker cannot post into a
/// destroyed strip (SBS-905).
#[derive(Clone, Debug)]
pub struct AutoCopyHintSlot {
    hint: Arc<AtomicU8>,
}

impl AutoCopyHintSlot {
    pub fn new() -> Self {
        Self {
            hint: Arc::new(AtomicU8::new(AutoCopyHint::Pending as u8)),
        }
    }

    pub fn set(&self, hint: AutoCopyHint) {
        self.hint.store(hint as u8, Ordering::Release);
    }

    pub fn get(&self) -> AutoCopyHint {
        match self.hint.load(Ordering::Acquire) {
            1 => AutoCopyHint::Succeeded,
            2 => AutoCopyHint::Failed,
            _ => AutoCopyHint::Pending,
        }
    }

    #[cfg(test)]
    fn store_raw(&self, value: u8) {
        self.hint.store(value, Ordering::Release);
    }
}

/// Hint line for the contact strip. Only a landed auto-copy may paint ✓ copied.
fn picker_hint(status: AutoCopyHint, can_share: bool) -> String {
    let prefix = match status {
        AutoCopyHint::Succeeded => COPIED_MARK,
        AutoCopyHint::Pending => "copying\u{2026}",
        AutoCopyHint::Failed => "not copied",
    };
    let actions = if can_share {
        HINT_ACTIONS
    } else {
        HINT_ACTIONS_WITHOUT_SHARE
    };
    format!("{prefix} \u{2014} {actions}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    Choose(usize),
    Tweak(usize),
    Share(usize),
    Pin,
    CopyText,
    Cancel,
    Discard,
    Hover(i32),
}

fn key_action(vk: u16, hover: i32, count: usize, can_share: bool) -> Option<KeyAction> {
    let selected = (count > 0).then(|| (hover.max(0) as usize).min(count - 1));
    match vk {
        v if v == VK_ESCAPE.0 => Some(KeyAction::Cancel),
        v if v == VK_DELETE.0 => Some(KeyAction::Discard),
        v if v == VK_RETURN.0 => selected.map(KeyAction::Choose),
        0x54 => selected.map(KeyAction::Tweak), // T
        // S is Share only when this build can actually upload.
        0x53 if can_share => selected.map(KeyAction::Share),
        0x50 => Some(KeyAction::Pin),      // P
        0x43 => Some(KeyAction::CopyText), // C
        // Up and Down too: wide captures stack the variants vertically.
        v if (v == VK_LEFT.0 || v == VK_UP.0) && count > 0 => Some(KeyAction::Hover(
            (hover.max(0) - 1).rem_euclid(count as i32),
        )),
        v if (v == VK_RIGHT.0 || v == VK_DOWN.0) && count > 0 => {
            Some(KeyAction::Hover((hover + 1).rem_euclid(count as i32)))
        }
        v if (0x31..=0x39).contains(&v) => {
            let index = (v - 0x31) as usize;
            (index < count).then_some(KeyAction::Choose(index))
        }
        _ => None,
    }
}

fn should_cancel_on_deactivate(action_chosen: bool, suspended: bool, visible_for_ms: u128) -> bool {
    !action_chosen && !suspended && visible_for_ms > 500
}

pub enum PickAction {
    /// Copy + save this variant.
    Choose(usize),
    /// Esc or a click away: the auto-copy stands.
    Cancel,
    /// Del: throw the capture away, auto-copy included.
    Discard,
    /// Open the tweak panel on this variant.
    Tweak(usize),
    /// Export this variant, upload it, and copy the link — same destination
    /// as the tweak editor's and history browser's Share, just without a
    /// window to open first.
    Share(usize),
    /// Float the raw capture as a topmost reference pin.
    Pin,
    /// OCR the raw capture and copy the text.
    CopyText,
    /// PrtScn pressed while the strip was open: the user re-entered the
    /// overlay and made a new selection, replacing the pending shot.
    Reshoot(crate::overlay::Selection, HMONITOR),
}

struct Thumb {
    bgra: Vec<u8>,
    label: Vec<u16>,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
}

/// Where one variant sits inside the strip. Paint and hit-testing work off
/// these directly, so the layout is free to arrange them any way it likes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Debug, PartialEq, Eq)]
struct Layout {
    cells: Vec<Cell>,
    width: i32,
    height: i32,
}

/// Arrange `aspects` (width / height per variant) inside the work area.
///
/// The result never exceeds the work area — a wide capture like the taskbar
/// used to compute a strip several monitors long and spill off screen. Wide
/// content stacks into rows instead, where each variant gets the full width.
///
/// `hint_w` is the measured width of the hint line. The strip is widened to
/// fit it, with the thumbnails centred, so a narrow stacked strip no longer
/// cuts off the copy status and the keys at both ends.
fn layout(aspects: &[f32], work_w: i32, work_h: i32, m: &Metrics, hint_w: i32) -> Layout {
    let n = aspects.len() as i32;
    let max_w = work_w - m.edge * 2;
    let hint_fit = (hint_w + m.margin * 2).min(max_w);
    if n == 0 {
        return Layout {
            cells: Vec::new(),
            width: (m.margin * 2).max(hint_fit),
            height: m.margin * 2,
        };
    }
    // Sanitize: a degenerate preview must not poison the whole layout.
    let aspects: Vec<f32> = aspects
        .iter()
        .map(|a| {
            if a.is_finite() && *a > 0.0 {
                a.clamp(0.01, 100.0)
            } else {
                1.0
            }
        })
        .collect();
    let sum_aspect: f32 = aspects.iter().sum();
    let max_aspect = aspects.iter().cloned().fold(0.01f32, f32::max);

    let chrome_h = m.margin * 2 + m.hint_h + m.edge + m.bottom_inset;
    let stacked = n > 1 && sum_aspect / n as f32 > STACK_ASPECT;

    // Fit against both axes. Whatever height falls out is the height: a floor
    // here would be a constraint violation, not a nicer picture.
    let cells: Vec<Cell> = if stacked {
        let avail_w = (work_w - m.margin * 2 - m.edge * 3).max(80) as f32;
        let avail_h = (work_h - chrome_h - m.gap * (n - 1)).max(n * 8);
        let row_h = (avail_h / n - m.label_h).max(4);
        let thumb_h = m
            .thumb_h
            .min((avail_w / max_aspect) as i32)
            .min(row_h)
            .max(1);
        let widest = aspects
            .iter()
            .map(|a| (a * thumb_h as f32) as i32)
            .fold(1, i32::max);
        let cells = aspects
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let w = ((a * thumb_h as f32) as i32).max(1);
                Cell {
                    x: m.margin + (widest - w) / 2,
                    y: m.margin + i as i32 * (thumb_h + m.label_h + m.gap),
                    w,
                    h: thumb_h,
                }
            })
            .collect();
        cells
    } else {
        let avail_w = (work_w - m.margin * 2 - m.gap * (n - 1) - m.edge * 3).max(80) as f32;
        let avail_h = (work_h - chrome_h - m.label_h).max(4);
        let thumb_h = m
            .thumb_h
            .min((avail_w / sum_aspect) as i32)
            .min(avail_h)
            .max(1);
        let mut x = m.margin;
        let cells = aspects
            .iter()
            .map(|a| {
                let w = ((a * thumb_h as f32) as i32).max(1);
                let cell = Cell {
                    x,
                    y: m.margin,
                    w,
                    h: thumb_h,
                };
                x += w + m.gap;
                cell
            })
            .collect();
        cells
    };

    let mut cells = cells;
    let right = cells.iter().map(|c| c.x + c.w).max().unwrap_or(m.margin);
    let bottom = cells.iter().map(|c| c.y + c.h).max().unwrap_or(m.margin);
    let natural_w = right + m.margin;
    if hint_fit > natural_w {
        let shift = (hint_fit - natural_w) / 2;
        for c in &mut cells {
            c.x += shift;
        }
    }

    // Belt and braces: whatever the arithmetic above produced, the window is
    // never allowed off the monitor it was asked to appear on.
    Layout {
        cells,
        width: natural_w.max(hint_fit).min(max_w).max(120),
        height: (bottom + m.label_h + m.hint_h + m.edge)
            .min(work_h - m.edge * 2)
            .max(80),
    }
}

struct State {
    thumbs: Vec<Thumb>,
    hover: i32,
    action: Option<PickAction>,
    shown_at: std::time::Instant,
    font: HFONT,
    font_small: HFONT,
    width: i32,
    height: i32,
    metrics: Metrics,
    /// True while a nested reshoot overlay is running — suppresses the
    /// cancel-on-focus-loss behavior.
    suspended: bool,
    theme: crate::theme::Theme,
    /// Cached at open: Share is offered only in a build with the `share`
    /// feature and a configured share server.
    can_share: bool,
    auto_copy: AutoCopyHintSlot,
    painted_hint: AutoCopyHint,
}

fn to_bgra(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::with_capacity((img.width() * img.height() * 4) as usize);
    for p in img.pixels() {
        out.extend_from_slice(&[p[2], p[1], p[0], 255]);
    }
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe fn make_font(height: i32) -> HFONT {
    CreateFontW(
        height,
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
    )
}

/// Width in pixels of the longest hint line (any copy status) in `font`.
unsafe fn widest_hint(font: HFONT, can_share: bool) -> i32 {
    let hdc = GetDC(None);
    if hdc.is_invalid() {
        return 0;
    }
    let old = SelectObject(hdc, font.into());
    let widest = [
        AutoCopyHint::Pending,
        AutoCopyHint::Succeeded,
        AutoCopyHint::Failed,
    ]
    .iter()
    .map(|status| {
        let text = wide(&picker_hint(*status, can_share));
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &text, &mut size);
        size.cx
    })
    .max()
    .unwrap_or(0);
    SelectObject(hdc, old);
    ReleaseDC(None, hdc);
    widest
}

unsafe fn state_of(hwnd: HWND) -> Option<&'static mut State> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    ptr.as_mut()
}

fn hit_test(state: &State, mx: i32, my: i32) -> i32 {
    for (i, t) in state.thumbs.iter().enumerate() {
        if mx >= t.x && mx < t.x + t.w && my >= t.y && my < t.y + t.h + state.metrics.label_h {
            return i as i32;
        }
    }
    -1
}

unsafe fn paint(hdc: HDC, state: &State) {
    let bg = CreateSolidBrush(state.theme.panel);
    FillRect(
        hdc,
        &RECT {
            left: 0,
            top: 0,
            right: state.width,
            bottom: state.height,
        },
        bg,
    );
    let _ = DeleteObject(bg.into());
    SetBkMode(hdc, TRANSPARENT);

    for (i, t) in state.thumbs.iter().enumerate() {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: t.w,
                biHeight: -t.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        StretchDIBits(
            hdc,
            t.x,
            t.y,
            t.w,
            t.h,
            0,
            0,
            t.w,
            t.h,
            Some(t.bgra.as_ptr() as *const _),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );

        let hovered = i as i32 == state.hover;
        if hovered {
            let accent = CreateSolidBrush(state.theme.accent);
            let (off, line) = (state.metrics.outline_offset, state.metrics.outline);
            let (x0, y0, x1, y1) = (t.x - off, t.y - off, t.x + t.w + off, t.y + t.h + off);
            for r in [
                RECT {
                    left: x0,
                    top: y0,
                    right: x1,
                    bottom: y0 + line,
                },
                RECT {
                    left: x0,
                    top: y1 - line,
                    right: x1,
                    bottom: y1,
                },
                RECT {
                    left: x0,
                    top: y0,
                    right: x0 + line,
                    bottom: y1,
                },
                RECT {
                    left: x1 - line,
                    top: y0,
                    right: x1,
                    bottom: y1,
                },
            ] {
                FillRect(hdc, &r, accent);
            }
            let _ = DeleteObject(accent.into());
        }

        SelectObject(hdc, state.font.into());
        SetTextColor(
            hdc,
            if hovered {
                state.theme.accent
            } else {
                state.theme.text
            },
        );
        let mut label_rect = RECT {
            left: t.x,
            top: t.y + t.h + state.metrics.outline,
            right: t.x + t.w,
            bottom: t.y + t.h + state.metrics.label_h,
        };
        let mut label = t.label.clone();
        DrawTextW(
            hdc,
            &mut label,
            &mut label_rect,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER,
        );
    }

    // Hint line along the bottom.
    SelectObject(hdc, state.font_small.into());
    SetTextColor(hdc, state.theme.faint);
    let mut hint = wide(&picker_hint(state.auto_copy.get(), state.can_share));
    let mut hint_rect = RECT {
        left: 0,
        top: state.height - state.metrics.hint_h - state.metrics.hint_pad,
        right: state.width,
        bottom: state.height - state.metrics.hint_pad,
    };
    DrawTextW(
        hdc,
        &mut hint,
        &mut hint_rect,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER,
    );
}

unsafe fn finish(hwnd: HWND, state: &mut State, action: PickAction) {
    state.action = Some(action);
    let _ = DestroyWindow(hwnd);
}

/// PrtScn mid-pick: reopen the freeze-frame overlay so the user can snip
/// again like normal. The freeze happens while this strip is still on
/// screen, so the strip itself is snippable as a region. Esc in the overlay
/// returns to this strip untouched.
unsafe fn trigger_reshoot(hwnd: HWND, state: &mut State) {
    if state.suspended {
        return;
    }
    state.suspended = true;
    let result = crate::overlay::select(false, crate::config::Config::load().capture_delay_secs);
    state.suspended = false;
    match result {
        Ok(Some((sel, mon))) => finish(hwnd, state, PickAction::Reshoot(sel, mon)),
        _ => {
            // Cancelled — keep picking; reclaim focus from the dead overlay.
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => LRESULT(1), // double-buffered; skip background erase
        WM_PAINT => {
            if let Some(state) = state_of(hwnd) {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mem = CreateCompatibleDC(Some(hdc));
                let bmp = CreateCompatibleBitmap(hdc, state.width, state.height);
                let old = SelectObject(mem, bmp.into());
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
                SelectObject(mem, old);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(state) = state_of(hwnd) {
                let (mx, my) = (
                    (lparam.0 & 0xFFFF) as i16 as i32,
                    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                );
                let hover = hit_test(state, mx, my);
                if hover != state.hover && hover >= 0 {
                    state.hover = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(state) = state_of(hwnd) {
                let (mx, my) = (
                    (lparam.0 & 0xFFFF) as i16 as i32,
                    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                );
                let hit = hit_test(state, mx, my);
                if hit >= 0 {
                    finish(hwnd, state, PickAction::Choose(hit as usize));
                }
            }
            LRESULT(0)
        }
        // PrtScn historically arrives as key-up only.
        WM_KEYUP => {
            if let Some(state) = state_of(hwnd) {
                if wparam.0 as u16 == VK_SNAPSHOT.0 {
                    trigger_reshoot(hwnd, state);
                }
            }
            LRESULT(0)
        }
        WM_RETAKE => {
            if let Some(state) = state_of(hwnd) {
                trigger_reshoot(hwnd, state);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(state) = state_of(hwnd) {
                let vk = wparam.0 as u16;
                match key_action(vk, state.hover, state.thumbs.len(), state.can_share) {
                    Some(KeyAction::Cancel) => finish(hwnd, state, PickAction::Cancel),
                    Some(KeyAction::Discard) => finish(hwnd, state, PickAction::Discard),
                    Some(KeyAction::Choose(index)) => {
                        finish(hwnd, state, PickAction::Choose(index))
                    }
                    Some(KeyAction::Tweak(index)) => finish(hwnd, state, PickAction::Tweak(index)),
                    Some(KeyAction::Share(index)) => finish(hwnd, state, PickAction::Share(index)),
                    Some(KeyAction::Pin) => finish(hwnd, state, PickAction::Pin),
                    Some(KeyAction::CopyText) => finish(hwnd, state, PickAction::CopyText),
                    Some(KeyAction::Hover(index)) => {
                        state.hover = index;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    None => {}
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Clicking away cancels — but ignore the initial activation churn.
            if let Some(state) = state_of(hwnd) {
                if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE
                    && should_cancel_on_deactivate(
                        state.action.is_some(),
                        state.suspended,
                        state.shown_at.elapsed().as_millis(),
                    )
                {
                    finish(hwnd, state, PickAction::Cancel);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if let Some(state) = state_of(hwnd) {
                let status = state.auto_copy.get();
                if status != state.painted_hint {
                    state.painted_hint = status;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                if status != AutoCopyHint::Pending {
                    let _ = KillTimer(Some(hwnd), AUTO_COPY_TIMER);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), AUTO_COPY_TIMER);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Show the picker on `monitor`; `initial` is the preselected variant.
pub fn pick(
    previews: &[RgbaImage],
    names: &[&'static str],
    monitor: HMONITOR,
    initial: usize,
    auto_copy: AutoCopyHintSlot,
) -> Result<PickAction> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetMonitorInfoW(monitor, &mut mi)
            .ok()
            .context("monitor info")?
    };
    let work_w = mi.rcWork.right - mi.rcWork.left;
    let work_h = mi.rcWork.bottom - mi.rcWork.top;

    // Fit the strip inside the work area no matter what shape the content is —
    // a taskbar capture must not spill onto other monitors.
    let aspects: Vec<f32> = previews
        .iter()
        .map(|p| p.width() as f32 / p.height().max(1) as f32)
        .collect();
    let metrics = metrics(crate::dpi::scale_for_monitor(monitor));
    let (font, font_small) = unsafe {
        (
            make_font(-metrics.font_px),
            make_font(-metrics.font_small_px),
        )
    };
    let can_share = crate::share::available();
    let hint_w = unsafe { widest_hint(font_small, can_share) };
    let plan = layout(&aspects, work_w, work_h, &metrics, hint_w);

    let mut thumbs = Vec::new();
    for (i, p) in previews.iter().enumerate() {
        let cell = plan.cells[i];
        let resized = image::imageops::resize(
            p,
            cell.w as u32,
            cell.h as u32,
            image::imageops::FilterType::Triangle,
        );
        thumbs.push(Thumb {
            bgra: to_bgra(&resized),
            label: wide(&format!("{}  {}", i + 1, names.get(i).unwrap_or(&""))),
            w: cell.w,
            h: cell.h,
            x: cell.x,
            y: cell.y,
        });
    }
    let (total_w, total_h) = (plan.width, plan.height);

    let win_x = (mi.rcWork.left + (work_w - total_w) / 2).clamp(
        mi.rcWork.left + metrics.edge,
        (mi.rcWork.right - total_w - metrics.edge).max(mi.rcWork.left + metrics.edge),
    );
    let win_y =
        (mi.rcWork.top + work_h - total_h - metrics.bottom_inset).max(mi.rcWork.top + metrics.edge);

    let mut state = Box::new(State {
        thumbs,
        hover: (initial.min(previews.len().saturating_sub(1))) as i32,
        action: None,
        shown_at: std::time::Instant::now(),
        font,
        font_small,
        width: total_w,
        height: total_h,
        metrics,
        suspended: false,
        theme: crate::theme::current(),
        can_share,
        auto_copy,
        painted_hint: AutoCopyHint::Pending,
    });

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("matteshot_picker"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("matteshot_picker"),
            w!("Matteshot — pick a matte"),
            WS_POPUP | WS_VISIBLE,
            win_x,
            win_y,
            total_w,
            total_h,
            None,
            None,
            Some(hinstance.into()),
            Some(&mut *state as *mut State as *const _),
        )?;

        // Window-owned timer: a late worker cannot post into a destroyed HWND.
        // CreateWindow(WS_VISIBLE) may have painted Pending already. If the
        // write landed in that gap, repaint now; otherwise poll until it does.
        let status = state.auto_copy.get();
        if status == AutoCopyHint::Pending {
            let _ = SetTimer(Some(hwnd), AUTO_COPY_TIMER, AUTO_COPY_TIMER_MS, None);
        } else {
            state.painted_hint = status;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        let region = CreateRoundRectRgn(0, 0, total_w, total_h, metrics.corner, metrics.corner);
        SetWindowRgn(hwnd, Some(region), true);
        let _ = SetForegroundWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // The resident hotkeys arrive as thread messages that would
            // otherwise be swallowed by this modal loop; PrtScn mid-pick
            // means "shoot the strip itself".
            if msg.hwnd.0.is_null() && msg.message == WM_HOTKEY {
                let _ = PostMessageW(Some(hwnd), WM_RETAKE, WPARAM(0), LPARAM(0));
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DeleteObject(state.font.into());
        let _ = DeleteObject(state.font_small.into());
    }

    Ok(state.action.unwrap_or(PickAction::Cancel))
}

#[cfg(test)]
mod tests {
    use super::{
        key_action, layout, metrics, picker_hint, should_cancel_on_deactivate, AutoCopyHint,
        AutoCopyHintSlot, KeyAction, COPIED_MARK,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_BACK, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_UP,
    };

    #[test]
    fn picker_shortcuts_choose_the_visible_variant() {
        assert_eq!(
            key_action(VK_RETURN.0, 3, 7, true),
            Some(KeyAction::Choose(3))
        );
        assert_eq!(key_action(0x54, 3, 7, true), Some(KeyAction::Tweak(3)));
        assert_eq!(key_action(0x53, 3, 7, true), Some(KeyAction::Share(3)));
        assert_eq!(key_action(0x50, 3, 7, true), Some(KeyAction::Pin));
        assert_eq!(key_action(0x43, 3, 7, true), Some(KeyAction::CopyText));
        assert_eq!(key_action(VK_ESCAPE.0, 3, 7, true), Some(KeyAction::Cancel));
        assert_eq!(
            key_action(VK_DELETE.0, 3, 7, true),
            Some(KeyAction::Discard)
        );
        assert_eq!(key_action(VK_BACK.0, 3, 7, true), None);
        // Up and Down walk a stacked strip the same way Left and Right do.
        assert_eq!(key_action(VK_UP.0, 3, 7, true), Some(KeyAction::Hover(2)));
        assert_eq!(key_action(VK_DOWN.0, 3, 7, true), Some(KeyAction::Hover(4)));
    }

    /// Share is offered only when an upload can actually happen.
    #[test]
    fn picker_does_not_offer_share_when_it_cannot_upload() {
        assert_eq!(key_action(0x53, 3, 7, false), None);
        assert_eq!(key_action(0x54, 3, 7, false), Some(KeyAction::Tweak(3)));
        let sharing = picker_hint(AutoCopyHint::Succeeded, true);
        let default_build = picker_hint(AutoCopyHint::Succeeded, false);
        assert!(sharing.contains("S share"), "{sharing}");
        assert!(!default_build.contains("S share"), "{default_build}");
        assert!(default_build.contains("T tweak"), "{default_build}");
        assert!(default_build.contains("C copy text"), "{default_build}");
    }

    #[test]
    fn picker_arrows_wrap_and_recover_an_unset_hover() {
        assert_eq!(key_action(VK_LEFT.0, 0, 7, true), Some(KeyAction::Hover(6)));
        assert_eq!(
            key_action(VK_RIGHT.0, 6, 7, true),
            Some(KeyAction::Hover(0))
        );
        assert_eq!(
            key_action(VK_RIGHT.0, -1, 7, true),
            Some(KeyAction::Hover(0))
        );
        assert_eq!(
            key_action(VK_LEFT.0, -1, 7, true),
            Some(KeyAction::Hover(6))
        );
    }

    #[test]
    fn numeric_shortcuts_cannot_select_a_missing_variant() {
        assert_eq!(key_action(0x31, 0, 7, true), Some(KeyAction::Choose(0)));
        assert_eq!(key_action(0x37, 0, 7, true), Some(KeyAction::Choose(6)));
        assert_eq!(key_action(0x38, 0, 7, true), None);
        assert_eq!(key_action(VK_RETURN.0, 0, 0, true), None);
        assert_eq!(key_action(VK_RIGHT.0, 0, 0, true), None);
    }

    /// Every cell inside the window, and the window inside the work area.
    fn assert_contained(aspects: &[f32], work_w: i32, work_h: i32) {
        let plan = layout(aspects, work_w, work_h, &metrics(1.0), 0);
        assert_eq!(plan.cells.len(), aspects.len());
        assert!(
            plan.width <= work_w && plan.height <= work_h,
            "window {}x{} exceeds work area {}x{}",
            plan.width,
            plan.height,
            work_w,
            work_h
        );
        for (i, c) in plan.cells.iter().enumerate() {
            assert!(c.w >= 1 && c.h >= 1, "cell {i} is degenerate: {c:?}");
            assert!(
                c.x >= 0 && c.y >= 0 && c.x + c.w <= plan.width && c.y + c.h <= plan.height,
                "cell {i} {c:?} escapes the {}x{} window",
                plan.width,
                plan.height
            );
        }
    }

    #[test]
    fn a_taskbar_capture_stays_on_one_monitor() {
        // 2560x48 plus matte padding: the shape that used to run off screen.
        assert_contained(&[20.0; 7], 2560, 1392);
        assert_contained(&[20.0; 7], 1280, 680);
        // Stacked rows, so each variant is wider than the old strip allowed.
        let plan = layout(&[20.0; 7], 2560, 1392, &metrics(1.0), 0);
        assert!(plan.cells[0].w > 1000, "stacked rows should use the width");
        assert!(plan.cells[1].y > plan.cells[0].y, "variants should stack");
    }

    #[test]
    fn extreme_aspects_never_overflow_the_work_area() {
        for aspects in [
            vec![100.0; 7], // a one-pixel-tall sliver
            vec![0.01; 7],  // a full-page scroll capture
            vec![1.0; 7],
            vec![0.5; 1],
            vec![f32::NAN, f32::INFINITY, 0.0, -3.0],
        ] {
            assert_contained(&aspects, 2560, 1392);
            assert_contained(&aspects, 1366, 728);
        }
        assert_contained(&[], 2560, 1392);
    }

    #[test]
    fn a_narrow_stacked_strip_widens_to_fit_the_hint() {
        // A 460x80 region: stacked, with thumbs far narrower than the hint
        // line, which used to be cut off at both ends.
        let m = metrics(1.0);
        let narrow = layout(&[3.97; 7], 1280, 752, &m, 0);
        let hint_w = 640;
        assert!(
            narrow.width < hint_w,
            "precondition: strip narrower than hint"
        );
        let plan = layout(&[3.97; 7], 1280, 752, &m, hint_w);
        assert_eq!(plan.width, hint_w + m.margin * 2);
        assert_eq!(plan.height, narrow.height);
        for (wide, thin) in plan.cells.iter().zip(&narrow.cells) {
            assert_eq!((wide.w, wide.h, wide.y), (thin.w, thin.h, thin.y));
            let (left, right) = (wide.x, plan.width - wide.x - wide.w);
            assert!(
                (left - right).abs() <= 2,
                "thumbs stay centred: {left} vs {right}"
            );
        }
        // Never wider than the work area, however long the hint.
        let capped = layout(&[3.97; 7], 1280, 752, &m, 5000);
        assert_eq!(capped.width, 1280 - m.edge * 2);
        for c in &capped.cells {
            assert!(c.x >= 0 && c.x + c.w <= capped.width);
        }
        // A strip already wider than the hint is left alone.
        let row = layout(&[1.6; 7], 2560, 1392, &m, 0);
        assert!(row.width > hint_w + m.margin * 2);
        assert_eq!(layout(&[1.6; 7], 2560, 1392, &m, hint_w), row);
    }

    #[test]
    fn ordinary_captures_keep_the_horizontal_strip() {
        let plan = layout(&[1.6; 7], 2560, 1392, &metrics(1.0), 0);
        assert!(plan.cells.iter().all(|c| c.y == plan.cells[0].y), "one row");
        assert_eq!(plan.cells[0].h, 168, "and full-size thumbs");
        assert!(plan.cells[1].x > plan.cells[0].x);
    }

    #[test]
    fn the_strip_grows_with_the_monitor_scale() {
        // Per-monitor DPI aware means nothing scales this for us. On a 200%
        // display the same capture gets thumbnails twice as tall, with the
        // margins, labels and hint line to match.
        let (base, double) = (metrics(1.0), metrics(2.0));
        assert_eq!((base.thumb_h, base.label_h, base.hint_h), (168, 22, 20));
        assert_eq!((base.font_px, base.font_small_px), (14, 12));
        assert_eq!(
            (double.thumb_h, double.label_h, double.hint_h),
            (336, 44, 40)
        );
        assert_eq!((double.font_px, double.font_small_px), (28, 24));
        assert_eq!(double.margin, base.margin * 2);
        assert_eq!(double.gap, base.gap * 2);
        assert_eq!(double.bottom_inset, base.bottom_inset * 2);

        // A 5K panel at 200% has the same room in design units as 2560x1440
        // at 100%, so the strip lays out the same way at twice the size.
        let small = layout(&[1.6; 7], 2560, 1392, &base, 0);
        let large = layout(&[1.6; 7], 5120, 2784, &double, 0);
        assert_eq!(small.cells[0].h, 168);
        assert_eq!(large.cells[0].h, 336);
        assert_eq!(large.cells[0].x, small.cells[0].x * 2);
        assert!((large.width - small.width * 2).abs() <= 7 * 2);
        assert!(large.width <= 5120 && large.height <= 2784);
    }

    #[test]
    fn focus_loss_only_cancels_a_stable_unsuspended_picker() {
        assert!(!should_cancel_on_deactivate(false, false, 500));
        assert!(should_cancel_on_deactivate(false, false, 501));
        assert!(!should_cancel_on_deactivate(true, false, 1_000));
        assert!(!should_cancel_on_deactivate(false, true, 1_000));
    }

    /// In-flight write is not a landed copy. The strip must not paint ✓ copied
    /// just because the worker was spawned (SBS-905).
    #[test]
    fn in_flight_auto_copy_does_not_paint_copied() {
        let hint = picker_hint(AutoCopyHint::Pending, true);
        assert!(!hint.contains(COPIED_MARK), "{hint}");
        assert!(!hint.contains('\u{2713}'), "{hint}");
        assert!(!hint.contains("copied"), "{hint}");
        assert!(hint.contains("copying"), "{hint}");
    }

    /// A failed clipboard or save is not "nothing happened" and not success.
    #[test]
    fn failed_auto_copy_does_not_paint_copied() {
        let hint = picker_hint(AutoCopyHint::Failed, true);
        assert!(!hint.contains(COPIED_MARK), "{hint}");
        assert!(!hint.contains('\u{2713}'), "{hint}");
        assert!(hint.contains("not copied"), "{hint}");
        assert_ne!(hint, picker_hint(AutoCopyHint::Pending, true));
    }

    #[test]
    fn landed_auto_copy_paints_copied() {
        let hint = picker_hint(AutoCopyHint::Succeeded, true);
        assert!(hint.contains(COPIED_MARK), "{hint}");
        assert!(hint.starts_with(COPIED_MARK), "{hint}");
    }

    /// Garbage in the slot is Pending, never a forged success (SBS-905).
    #[test]
    fn unknown_slot_value_is_pending_not_copied() {
        let slot = AutoCopyHintSlot::new();
        assert_eq!(slot.get(), AutoCopyHint::Pending);
        slot.set(AutoCopyHint::Succeeded);
        assert_eq!(slot.get(), AutoCopyHint::Succeeded);
        slot.set(AutoCopyHint::Failed);
        assert_eq!(slot.get(), AutoCopyHint::Failed);
        for raw in [0, 3, 255] {
            slot.store_raw(raw);
            assert_eq!(slot.get(), AutoCopyHint::Pending, "raw {raw}");
            assert!(!picker_hint(slot.get(), true).contains(COPIED_MARK));
        }
    }
}
