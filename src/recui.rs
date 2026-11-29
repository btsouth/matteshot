//! The recording stop pill: a small always-on-top widget showing elapsed
//! time with a Stop button. Excluded from screen capture so it never
//! appears in the recording it controls.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::Result;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetMonitorInfoW, InvalidateRect, MonitorFromWindow, SelectObject, SetBkMode, SetTextColor,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, HDC,
    HFONT, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, TranslateMessage,
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HTCAPTION, IDC_ARROW, MSG,
    WDA_EXCLUDEFROMCAPTURE, WM_DESTROY, WM_ERASEBKGND, WM_HOTKEY, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

use crate::record::{Progress, Target};

struct UiState {
    progress: Arc<Progress>,
    theme: crate::theme::Theme,
    font: HFONT,
    font_small: HFONT,
    layout: PillLayout,
    hover: bool,
}

/// Recording pill measurements in device pixels for one monitor scale.
///
/// The process is per-monitor DPI aware, so Windows scales nothing for it:
/// at raw pixels the pill and its Stop button were half size on a 200%
/// display, which is a small target to hit while a recording runs.
#[derive(Clone, Copy, Debug)]
struct PillLayout {
    width: i32,
    height: i32,
    font_px: i32,
    font_small_px: i32,
    /// The red recording dot.
    dot: RECT,
    /// Left and right edges of the elapsed-time text.
    time_left: i32,
    time_right: i32,
    stop_rect: RECT,
    /// Gap between Stop and the shortcut hint, and the hint's right margin.
    hint_gap: i32,
    hint_margin: i32,
    /// Gap between the pill and the bottom of the work area.
    bottom_offset: i32,
}

fn pill_layout(scale: f32) -> PillLayout {
    let sc = |value: i32| crate::dpi::px(value, scale);
    let (width, height) = (sc(260), sc(40));
    let cy = height / 2;
    PillLayout {
        width,
        height,
        font_px: sc(16),
        font_small_px: sc(13),
        dot: RECT {
            left: sc(14),
            top: cy - sc(5),
            right: sc(24),
            bottom: cy + sc(5),
        },
        time_left: sc(34),
        time_right: sc(104),
        stop_rect: RECT {
            left: sc(108),
            top: sc(7),
            right: sc(166),
            bottom: height - sc(7),
        },
        hint_gap: sc(10),
        hint_margin: sc(8),
        bottom_offset: sc(24),
    }
}

unsafe fn state_of(hwnd: HWND) -> Option<&'static mut UiState> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut UiState;
    ptr.as_mut()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe fn paint(hdc: HDC, state: &UiState) {
    let layout = state.layout;
    let bg = CreateSolidBrush(state.theme.panel);
    FillRect(
        hdc,
        &RECT {
            left: 0,
            top: 0,
            right: layout.width,
            bottom: layout.height,
        },
        bg,
    );
    let _ = DeleteObject(bg.into());
    SetBkMode(hdc, windows::Win32::Graphics::Gdi::TRANSPARENT);

    // Red dot.
    let dot = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x004444EF));
    FillRect(hdc, &layout.dot, dot);
    let _ = DeleteObject(dot.into());

    let secs = state.progress.started.elapsed().as_secs();
    let label = format!("{:02}:{:02}", secs / 60, secs % 60);
    SelectObject(hdc, state.font.into());
    SetTextColor(hdc, state.theme.text);
    let mut t = wide(&label);
    let mut rc = RECT {
        left: layout.time_left,
        top: 0,
        right: layout.time_right,
        bottom: layout.height,
    };
    DrawTextW(hdc, &mut t, &mut rc, DT_SINGLELINE | DT_VCENTER);

    // Stop button.
    let fill = CreateSolidBrush(if state.hover {
        state.theme.accent
    } else {
        state.theme.chip
    });
    FillRect(hdc, &layout.stop_rect, fill);
    let _ = DeleteObject(fill.into());
    SelectObject(hdc, state.font_small.into());
    SetTextColor(
        hdc,
        if state.hover {
            state.theme.accent_text
        } else {
            state.theme.text
        },
    );
    let mut s = wide("Stop");
    let mut sr = layout.stop_rect;
    DrawTextW(hdc, &mut s, &mut sr, DT_CENTER | DT_SINGLELINE | DT_VCENTER);

    SelectObject(hdc, state.font_small.into());
    SetTextColor(hdc, state.theme.faint);
    let mut h = wide("Ctrl+Shift+R");
    let mut hr = RECT {
        left: layout.stop_rect.right + layout.hint_gap,
        top: 0,
        right: layout.width - layout.hint_margin,
        bottom: layout.height,
    };
    DrawTextW(hdc, &mut h, &mut hr, DT_SINGLELINE | DT_VCENTER);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => LRESULT(1),
        // The recorder controls must never steal focus from a game or other
        // hardware-rendered target.
        WM_MOUSEACTIVATE => LRESULT(3), // MA_NOACTIVATE
        // Draggable by its body, but not by the Stop button.
        WM_NCHITTEST => {
            let res = DefWindowProcW(hwnd, msg, wparam, lparam);
            if let Some(state) = state_of(hwnd) {
                let mut pt = windows::Win32::Foundation::POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                let r = state.layout.stop_rect;
                if pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom {
                    return res;
                }
            }
            LRESULT(HTCAPTION as isize)
        }
        WM_PAINT => {
            if let Some(state) = state_of(hwnd) {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hdc, state);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if let Some(state) = state_of(hwnd) {
                if state.progress.stop.load(Ordering::Relaxed) {
                    // The worker died (encoder error) — close the pill.
                    let _ = DestroyWindow(hwnd);
                } else {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(state) = state_of(hwnd) {
                let (x, y) = (
                    (lparam.0 & 0xFFFF) as i16 as i32,
                    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                );
                let r = state.layout.stop_rect;
                let hot = x >= r.left && x < r.right && y >= r.top && y < r.bottom;
                if hot != state.hover {
                    state.hover = hot;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), 1);
            let _ = UnregisterHotKey(Some(hwnd), 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn make_font(h: i32, weight: i32) -> HFONT {
    CreateFontW(
        h,
        0,
        0,
        0,
        weight,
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

/// Show the pill and pump messages until the user stops.
pub fn run(progress: Arc<Progress>, target: Target) -> Result<()> {
    // Bottom-center of the monitor being recorded, in that monitor's scale.
    let anchor = match target {
        Target::Window(h) => unsafe {
            MonitorFromWindow(HWND(h as *mut _), MONITOR_DEFAULTTOPRIMARY)
        },
        Target::Region(_, m) => windows::Win32::Graphics::Gdi::HMONITOR(m as *mut _),
    };
    let layout = pill_layout(crate::dpi::scale_for_monitor(anchor));
    let (cw, ch) = (layout.width, layout.height);
    let theme = crate::theme::current();
    let mut state = Box::new(UiState {
        progress,
        theme,
        font: unsafe { make_font(-layout.font_px, 600) },
        font_small: unsafe { make_font(-layout.font_small_px, 400) },
        layout,
        hover: false,
    });

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("matteshot_recui"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(anchor, &mut mi);
        let x = mi.rcWork.left + (mi.rcWork.right - mi.rcWork.left - cw) / 2;
        let y = mi.rcWork.bottom - ch - layout.bottom_offset;

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("matteshot_recui"),
            w!("Recording"),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            cw,
            ch,
            None,
            None,
            Some(hinstance.into()),
            Some(&mut *state as *mut UiState as *const _),
        )?;
        // Never let the controls appear in their own recording.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        // A chord remains available even though the pill deliberately never
        // activates, without stealing a normal application key from games.
        let _ = RegisterHotKey(
            Some(hwnd),
            1,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            0x52, // R
        );
        // The freeze-frame overlay was foreground while the user chose the
        // target. Hand focus back to the selected window before it renders.
        if let Target::Window(h) = target {
            let _ = SetForegroundWindow(HWND(h as *mut _));
        }
        SetTimer(Some(hwnd), 1, 250, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DeleteObject(state.font.into());
        let _ = DeleteObject(state.font_small.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::pill_layout;

    #[test]
    fn the_pill_keeps_its_design_size_at_100_percent() {
        let l = pill_layout(1.0);
        assert_eq!((l.width, l.height), (260, 40));
        assert_eq!((l.font_px, l.font_small_px), (16, 13));
        assert_eq!(
            (
                l.stop_rect.left,
                l.stop_rect.top,
                l.stop_rect.right,
                l.stop_rect.bottom
            ),
            (108, 7, 166, 33)
        );
        assert_eq!(
            (l.dot.left, l.dot.top, l.dot.right, l.dot.bottom),
            (14, 15, 24, 25)
        );
        assert_eq!((l.time_left, l.time_right), (34, 104));
        assert_eq!(l.bottom_offset, 24);
    }

    #[test]
    fn the_stop_button_grows_with_the_monitor_scale() {
        let l = pill_layout(2.0);
        assert_eq!((l.width, l.height), (520, 80));
        assert_eq!((l.font_px, l.font_small_px), (32, 26));
        assert_eq!(
            (
                l.stop_rect.left,
                l.stop_rect.top,
                l.stop_rect.right,
                l.stop_rect.bottom
            ),
            (216, 14, 332, 66)
        );
    }

    #[test]
    fn nothing_overlaps_or_leaves_the_pill_at_any_scale() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
            let l = pill_layout(scale);
            assert!(l.dot.right <= l.time_left, "scale {scale}");
            assert!(l.time_right <= l.stop_rect.left, "scale {scale}");
            assert!(l.stop_rect.right + l.hint_gap < l.width - l.hint_margin);
            assert!(l.stop_rect.top > 0 && l.stop_rect.bottom < l.height);
            assert!(l.dot.top >= 0 && l.dot.bottom <= l.height);
        }
    }
}
