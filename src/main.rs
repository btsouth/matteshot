#![windows_subsystem = "windows"]

mod annotate;
mod audio;
mod autostart_toggle;
mod capture;
mod completion;
mod compose;
mod config;
mod delay;
mod diagnostics;
mod dpi;
mod editing;
mod history;
mod hotkey;
mod icon;
mod installer;
mod ocr;
#[cfg(test)]
mod onboarding_docs;
mod output;
mod overlay;
mod picker;
mod pin;
mod probes;
mod prtscn;
mod recdone;
mod record;
mod recui;
mod release_manifest;
mod scroll;
mod settings;
mod share;
mod state_lock;
mod style;
mod theme;
mod theme_contrast;
mod thumb_decode;
mod tray;
mod trim;
mod tweak;
mod update;
mod video_edit;
mod video_speed;
mod welcome;
mod window;

use anyhow::{bail, Context, Result};
use image::RgbaImage;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, IsWindow, MessageBoxW, PostMessageW, MB_ICONERROR,
    MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MSG, WM_CLOSE, WM_HOTKEY,
};

use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::Config;
use crate::diagnostics::without_paths;
use crate::picker::PickAction;

const HOTKEY_ID: i32 = 1;
pub const HOTKEY_ID_PRTSCN: i32 = 2;
/// The optional extra shortcut that opens the overlay, as PrtScn does.
const HOTKEY_ID_SCREEN: i32 = 3;

/// Max dimension of the downscaled capture used for picker previews.
const PREVIEW_MAX: u32 = 480;

/// Ask every Matteshot surface to close on its own UI thread, then stop the
/// resident. The installer uses this instead of taskkill so recordings and
/// exports get their normal cancellation/finalization path.
fn request_graceful_shutdown() -> Result<()> {
    fn close_all(class_name: &str, label: &str) -> Result<()> {
        close_all_within(class_name, label, std::time::Duration::from_secs(30))
    }

    fn close_all_within(class_name: &str, label: &str, timeout: std::time::Duration) -> Result<()> {
        loop {
            let hwnd = match crate::window::find_by_class(class_name) {
                Some(hwnd) => hwnd,
                None => return Ok(()),
            };
            unsafe {
                PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
                    .with_context(|| format!("ask {label} to close"))?;
            }
            let deadline = std::time::Instant::now() + timeout;
            while unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                if std::time::Instant::now() >= deadline {
                    bail!("{label} is still busy; finish or cancel the current operation and try again");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    // Stop producers first. A recorder can open the editor while it finishes,
    // so the editor is deliberately closed after the capture surfaces.
    close_all("matteshot_recui", "the recorder")?;
    close_all("matteshot_scrollpill", "scroll capture")?;
    close_all("matteshot_delaypill", "delayed capture")?;
    close_all("matteshot_overlay", "the capture overlay")?;
    close_all("matteshot_picker", "the picker")?;
    close_all("matteshot_tweak", "the image editor")?;
    close_all("matteshot_recdone", "the video editor")?;
    close_all("matteshot_settings", "settings")?;
    close_all("matteshot_welcome", "welcome")?;
    close_all("matteshot_history", "History")?;
    close_all("matteshot_pin", "a pinned capture")?;
    // SBS-893: supervise_late_finalize has no window. Closing the tray next
    // would exit the resident mid-Finalize; the next start would then delete
    // the mid-write MP4. Wait the supervisor bound so Finalize can publish
    // or park the partial as Kept. This process's counter is empty when
    // `--quit` is a helper; the resident honors the same bound on tray
    // WM_CLOSE, so the tray close itself is allowed that long plus the
    // usual 30s unwind. A 30s tray wait here would return busy and the
    // installer would taskkill.
    if !record::wait_until_late_finalize_idle(record::LATE_FINALIZE_BOUND) {
        bail!("the recorder is still busy; finish or cancel the current operation and try again");
    }
    close_all_within("matteshot_tray", "Matteshot", record::QUIT_TRAY_WAIT)?;
    Ok(())
}

enum Source {
    /// Capture `hwnd` via WGC (with monitor-crop fallback). When `frozen` is
    /// set (overlay window pick), any live-capture failure uses those pixels
    /// instead of erroring out, and a `delayed` pick uses them outright.
    Window {
        hwnd: HWND,
        frozen: Option<RgbaImage>,
        delayed: bool,
    },
    Image(RgbaImage),
}

/// Where a window pick's pixels come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowPixels {
    /// The freeze-frame crop, exactly as it was on screen.
    Frozen,
    /// A fresh frame of the window, with the freeze-frame crop as fallback.
    LiveThenFrozen,
    /// A fresh frame of the window; there is no freeze to fall back on.
    Live,
}

/// Decide between the frozen crop and a live capture for a window pick.
///
/// A delayed capture exists to catch menus, tooltips and dropdowns. Those are
/// separate popup windows that close as soon as the overlay takes the
/// foreground, so a live frame of the window underneath never contains them.
/// The freeze taken when the countdown ended is the capture.
fn window_pixels(has_frozen: bool, delayed: bool) -> WindowPixels {
    match (has_frozen, delayed) {
        (true, true) => WindowPixels::Frozen,
        (true, false) => WindowPixels::LiveThenFrozen,
        (false, _) => WindowPixels::Live,
    }
}

/// Run a message loop until `open` reports the window is gone. Only for the
/// standalone diagnostic commands; the resident already has a loop.
fn pump_until_closed(open: fn() -> bool) {
    let mut msg = MSG::default();
    unsafe {
        while open() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Log a failed operation once, then hand the error back untouched.
///
/// Tagging happens at the branch that knows which operation ran, because every
/// capture path funnels into the same handler by the time the error surfaces,
/// and "something failed" is the one answer that would not help.
fn note_failure<T>(operation: &'static str, result: Result<T>) -> Result<T> {
    if let Err(error) = &result {
        diagnostics::log_failure(operation, error);
    }
    result
}

fn error_box(text: &str) {
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(HSTRING::from(text).as_ptr()),
            w!("Matteshot"),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Longest edge of the picker previews for a monitor scale.
///
/// The picker's thumbnails grow with the monitor's DPI, and previews composed
/// for 100% would be stretched soft to fill them. Capped at twice the base
/// size: previews are composed before the picker can open, so the cost is
/// time between the capture and the strip appearing.
fn preview_max_for(monitor_scale: f32) -> u32 {
    (PREVIEW_MAX as f32 * monitor_scale.clamp(1.0, 2.0)).round() as u32
}

fn previews_for(
    raw: &RgbaImage,
    styles: &[style::Style],
    monitor: HMONITOR,
    framing: (f32, Option<f32>),
) -> Vec<RgbaImage> {
    let (w, h) = (raw.width(), raw.height());
    let preview_max = preview_max_for(dpi::scale_for_monitor(monitor));
    let scale = (preview_max as f32 / w.max(h) as f32).min(1.0);
    let small = if scale < 1.0 {
        image::imageops::resize(
            raw,
            (w as f32 * scale) as u32,
            (h as f32 * scale) as u32,
            image::imageops::FilterType::Triangle,
        )
    } else {
        raw.clone()
    };

    let t0 = std::time::Instant::now();
    let previews = std::thread::scope(|s| {
        let handles: Vec<_> = styles
            .iter()
            .map(|st| {
                s.spawn(|| {
                    let opts = compose::ComposeOpts {
                        metric_scale: scale,
                        pad_factor: framing.0,
                        aspect: framing.1,
                    };
                    compose::compose_with(&small, st, &opts)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    eprintln!("timing: 6 previews in {:?}", t0.elapsed());
    previews
}

fn shoot(source: Source, monitor: HMONITOR, pick_override: Option<usize>) -> Result<()> {
    // Loaded fresh each capture so settings changes apply immediately.
    let cfg = Config::load();
    // Names the editor tab, so it is taken before the pixels are.
    let mut capture_title;
    let raw = match source {
        Source::Window {
            hwnd,
            frozen,
            delayed,
        } => {
            capture_title = window::title_of(hwnd);
            eprintln!("capturing: {capture_title}");
            // Overlay picks carry the freeze-frame crop of what the user
            // highlighted. Prefer a live WGC frame when the window is
            // capturable, but never let the monitor-crop fallback inside
            // `capture_window` mask a WGC rejection: for a window that has
            // since moved or dismissed (Ceiling's hover flyout hides when the
            // pointer leaves the widget) the monitor crop would "succeed" by
            // capturing whatever is behind it. The frozen crop is always what
            // the user actually saw, and after a delay it is the only frame
            // that still holds the menu the delay was for.
            match (window_pixels(frozen.is_some(), delayed), frozen) {
                (WindowPixels::Frozen, Some(frozen_img)) => frozen_img,
                (WindowPixels::LiveThenFrozen, Some(frozen_img)) => {
                    match capture::capture_window_wgc(hwnd) {
                        Ok(img) => img,
                        Err(e) => {
                            eprintln!(
                                "live window capture failed ({e:#}); using freeze-frame crop"
                            );
                            frozen_img
                        }
                    }
                }
                _ => capture::capture_window(hwnd).context("capture failed")?,
            }
        }
        Source::Image(img) => {
            capture_title = format!("Region {}\u{00d7}{}", img.width(), img.height());
            eprintln!("capturing: region {}x{}", img.width(), img.height());
            img
        }
    };
    if capture_title.trim().is_empty() {
        capture_title = format!("Capture {}\u{00d7}{}", raw.width(), raw.height());
    }
    let styles = style::variants(&raw);
    let names: Vec<&'static str> = styles.iter().map(|s| s.name).collect();

    // The preselected matte is exported and copied in the background the
    // moment the picker opens: pressing PrtScn already means "I want this on
    // my clipboard" — picking a number just switches which one.
    struct AutoCopy {
        canceled: bool,
        path: Option<std::path::PathBuf>,
        /// The clipboard's change counter right after the auto-copy landed,
        /// so it can be taken back without wiping anything copied since.
        clipboard: Option<u32>,
    }
    let auto = std::sync::Arc::new(std::sync::Mutex::new(AutoCopy {
        canceled: false,
        path: None,
        clipboard: None,
    }));
    // The padding and aspect last copied with, so the picker and auto-copy
    // frame the way the editor was last left.
    let framing = (cfg.framing().0, cfg.framing_aspect());
    let auto_copy_hint = picker::AutoCopyHintSlot::new();
    let preselect = cfg.last_style.min(styles.len().saturating_sub(1));
    let mut auto_worker = None;

    let action = match pick_override {
        Some(i) => {
            if i >= styles.len() {
                bail!("--pick must be 1..={}", styles.len());
            }
            PickAction::Choose(i)
        }
        None => {
            {
                let auto = auto.clone();
                let auto_copy_hint = auto_copy_hint.clone();
                let raw = raw.clone();
                let style = styles[preselect].clone();
                let (max_edge, dir) = (cfg.output_max_edge, cfg.save_dir());
                let source = capture_title.clone();
                let worker = std::thread::spawn(move || {
                    let styled = compose::export(&raw, &style, framing.0, framing.1, max_edge);
                    let styled = output::resize_to_max_edge(&styled, max_edge);
                    let mut st = auto.lock().unwrap();
                    if st.canceled {
                        return;
                    }
                    if let Ok(path) = output::save_png(&styled, style.name, &dir, Some(&source)) {
                        match output::to_clipboard(&styled, Some(&path)) {
                            Ok(()) => {
                                eprintln!("auto-copy [{}]: {}", style.name, path.display());
                                st.path = Some(path);
                                st.clipboard = Some(output::clipboard_sequence());
                                // Path first, then the hint: a picker that
                                // paints ✓ copied must already have a reusable file.
                                auto_copy_hint.set(picker::AutoCopyHint::Succeeded);
                            }
                            Err(error) => {
                                eprintln!("auto-copy failed [{}]: {error:#}", style.name);
                                auto_copy_hint.set(picker::AutoCopyHint::Failed);
                                let _ = std::fs::remove_file(path);
                            }
                        }
                    } else {
                        eprintln!("auto-copy failed [{}]: could not save capture", style.name);
                        auto_copy_hint.set(picker::AutoCopyHint::Failed);
                    }
                });
                auto_worker = Some(worker);
            }
            let previews = previews_for(&raw, &styles, monitor, framing);
            picker::pick(&previews, &names, monitor, cfg.last_style, auto_copy_hint)?
        }
    };

    // Helper: stop the auto-copy (if still running) and remove its file (if
    // it already landed) — used when the user's explicit action supersedes it.
    let cancel_auto = || {
        let mut st = auto.lock().unwrap();
        st.canceled = true;
        st.path.take()
    };
    // Take the auto-copy off the clipboard if it is still what is there.
    // Called once the worker is retired, so it cannot land afterwards.
    let unclip_auto = || {
        if let Some(sequence) = auto.lock().unwrap().clipboard.take() {
            if let Err(error) = output::clear_clipboard_if_unchanged(sequence) {
                eprintln!("could not take the auto-copy off the clipboard: {error:#}");
            }
        }
    };

    let chosen = match action {
        PickAction::Choose(i) => i,
        PickAction::Cancel => {
            // Esc keeps the auto-copy: the no-touch flow — PrtScn, select,
            // Esc, paste. Wait for the background attempt so a failed save or
            // clipboard write cannot disappear silently after the picker has
            // closed. Falling through retries the same output synchronously;
            // a second failure reaches the resident's visible error dialog.
            if let Some(worker) = auto_worker.take() {
                let _ = worker.join();
            }
            if let Some(path) = auto.lock().unwrap().path.take() {
                eprintln!("cancelled (auto-copy stands): {}", path.display());
                return Ok(());
            }
            eprintln!("background auto-copy failed; retrying synchronously");
            preselect
        }
        PickAction::Discard => {
            // Del: the capture was a mistake. Nothing it wrote may remain:
            // not the file, not its History row, not the clipboard.
            if let Some(path) = cancel_auto() {
                if let Err(error) = history::remove(&path) {
                    eprintln!("discard: {error:#}");
                    let _ = std::fs::remove_file(&path);
                }
            }
            unclip_auto();
            eprintln!("discarded");
            return Ok(());
        }
        PickAction::Pin => {
            return pin::show(raw, monitor);
        }
        PickAction::CopyText => {
            // The user wants text, not the image — retire the auto-copy so a
            // late-finishing export can't clobber the OCR text on the clipboard.
            if let Some(p) = cancel_auto() {
                let _ = std::fs::remove_file(p);
            }
            return ocr::copy_text(&raw);
        }
        PickAction::Tweak(i) => {
            // The tweak editor owns every later Copy action. Synchronize with
            // the background auto-copy before opening it so a slow clipboard
            // write cannot overwrite the user's edited result afterward.
            if let Some(p) = cancel_auto() {
                let _ = std::fs::remove_file(p);
            }
            // The editor is usually opened to redact or annotate. The
            // unedited auto-copy must not stay on the clipboard to be pasted
            // by mistake, and its file reference is now dead anyway.
            unclip_auto();
            // The editor is non-modal, so this returns immediately. PrtScn
            // while it is open is now just another capture: the hotkey reaches
            // the resident's loop as normal instead of tearing down the
            // editor and replaying a reshoot through here.
            return tweak::open(raw, styles, i, monitor, capture_title);
        }
        PickAction::Share(i) => {
            // The picker only offers S when a share server is configured in
            // a build that includes Share.
            if let Some(p) = cancel_auto() {
                let _ = std::fs::remove_file(p);
            }
            let styled =
                compose::export(&raw, &styles[i], framing.0, framing.1, cfg.output_max_edge);
            let styled = output::resize_to_max_edge(&styled, cfg.output_max_edge);
            let path = output::save_png(
                &styled,
                styles[i].name,
                &cfg.save_dir(),
                Some(&capture_title),
            )?;
            let url = share::share_file(&path).context("could not share this capture")?;
            output::open_url(&url);
            // The share itself already succeeded and the link is already
            // open in the browser; a clipboard miss here is a lesser,
            // recoverable failure and must not read as "sharing failed".
            if let Err(error) = output::text_to_clipboard(&url) {
                eprintln!("share link clipboard copy failed: {error:#}");
            }
            let _ = Config::update(|cfg| cfg.last_style = i);
            eprintln!("shared [{}]: {}", styles[i].name, url);
            return Ok(());
        }
        PickAction::Reshoot(sel, mon) => {
            // PrtScn mid-pick: the user re-snipped; replace the pending shot
            // (and its auto-copy — the new capture makes its own).
            if let Some(p) = cancel_auto() {
                let _ = std::fs::remove_file(p);
            }
            eprintln!("reshoot: replacing the pending capture");
            return match sel {
                overlay::Selection::Window {
                    hwnd,
                    frozen,
                    delayed,
                } => shoot(
                    Source::Window {
                        hwnd,
                        frozen: Some(frozen),
                        delayed,
                    },
                    mon,
                    None,
                ),
                overlay::Selection::Region(img) => shoot(Source::Image(img), mon, None),
                overlay::Selection::RecordWindow(h) => {
                    record::session(record::Target::window(h), cfg.record_gif)
                }
                overlay::Selection::RecordRegion(r, m) => {
                    record::session(record::Target::region(r, m), cfg.record_gif)
                }
                overlay::Selection::ScrollWindow(h, anchor) => {
                    let img = scroll::capture(scroll::Target::Window(h, anchor))?;
                    shoot(Source::Image(img), mon, None)
                }
                overlay::Selection::ScrollRegion(r, m, anchor) => {
                    let img = scroll::capture(scroll::Target::Region(r, m, anchor))?;
                    shoot(Source::Image(img), mon, None)
                }
                // Re-snipped into a delay. Run the countdown here rather than
                // handing back to shoot_overlay, which would open a fresh
                // undelayed overlay and make the user choose Delay twice.
                overlay::Selection::Delay(seconds) => {
                    // Persisted after the overlay closed, never during: the
                    // overlay's own timing log (freeze_ms) must not include
                    // config I/O.
                    if seconds != cfg.capture_delay_secs {
                        let _ = Config::update(|cfg| cfg.capture_delay_secs = seconds);
                    }
                    if note_failure("delay", delay::countdown(seconds))? {
                        shoot_overlay_delayed()
                    } else {
                        Ok(())
                    }
                }
            };
        }
    };

    // If they confirmed the preselected matte and the auto-copy already
    // landed, the work is done — don't export the same thing twice.
    let auto_path = cancel_auto();
    if chosen == preselect {
        if let Some(path) = &auto_path {
            let _ = Config::update(|cfg| cfg.last_style = chosen);
            eprintln!(
                "done [{}] (auto-copy reused): {}",
                styles[chosen].name,
                path.display()
            );
            return Ok(());
        }
    }

    let styled = compose::export(
        &raw,
        &styles[chosen],
        framing.0,
        framing.1,
        cfg.output_max_edge,
    );
    let styled = output::resize_to_max_edge(&styled, cfg.output_max_edge);
    let path = output::save_png(
        &styled,
        styles[chosen].name,
        &cfg.save_dir(),
        Some(&capture_title),
    )?;
    output::to_clipboard(&styled, Some(&path)).context("clipboard failed")?;
    // A different pick supersedes the auto-copied file.
    if let Some(old) = auto_path {
        if old != path {
            let _ = std::fs::remove_file(old);
        }
    }
    let _ = Config::update(|cfg| cfg.last_style = chosen);
    eprintln!(
        "done [{}]: {}x{} -> clipboard + {}",
        styles[chosen].name,
        styled.width(),
        styled.height(),
        path.display()
    );
    Ok(())
}

/// Reopen after a countdown that has already run.
fn shoot_overlay_delayed() -> Result<()> {
    shoot_overlay_from(true)
}

/// PrtScn / tray-click flow: freeze-frame overlay, then the picker.
fn shoot_overlay() -> Result<()> {
    shoot_overlay_from(false)
}

fn shoot_overlay_from(start_delayed: bool) -> Result<()> {
    // A delay reopens the overlay, so this is a loop rather than recursion:
    // the screen freezes the moment the overlay opens, so the only way to
    // catch a menu is to get out of the way, count down, and freeze again.
    let mut delayed = start_delayed;
    let mut seconds = Config::load().capture_delay_secs;
    loop {
        let selection = note_failure("overlay", overlay::select(delayed, seconds))?;
        match selection {
            Some((overlay::Selection::Delay(chosen), _)) => {
                // Picking a new delay from the overlay's own list arms it
                // immediately and becomes the new default. Persisted after
                // the overlay closed, never during (config I/O on that path
                // shows up in freeze_ms).
                if chosen != seconds {
                    seconds = chosen;
                    let _ = Config::update(|cfg| cfg.capture_delay_secs = chosen);
                }
                // Escape during the countdown abandons the capture rather than
                // bringing the overlay back.
                if !note_failure("delay", delay::countdown(seconds))? {
                    return Ok(());
                }
                // The reopened overlay says so, or coming back looks like a glitch.
                delayed = true;
            }
            other => return dispatch_selection(other),
        }
    }
}

/// Act on what the overlay returned. Delay never reaches here: the loop
/// above consumes it.
fn dispatch_selection(selection: Option<(overlay::Selection, HMONITOR)>) -> Result<()> {
    match selection {
        Some((
            overlay::Selection::Window {
                hwnd,
                frozen,
                delayed,
            },
            mon,
        )) => note_failure(
            "capture",
            shoot(
                Source::Window {
                    hwnd,
                    frozen: Some(frozen),
                    delayed,
                },
                mon,
                None,
            ),
        ),
        Some((overlay::Selection::Region(img), mon)) => {
            note_failure("capture", shoot(Source::Image(img), mon, None))
        }
        Some((overlay::Selection::RecordWindow(hwnd), _)) => note_failure(
            "record",
            record::session(record::Target::window(hwnd), Config::load().record_gif),
        ),
        Some((overlay::Selection::RecordRegion(r, mon), _)) => note_failure(
            "record",
            record::session(record::Target::region(r, mon), Config::load().record_gif),
        ),
        Some((overlay::Selection::ScrollWindow(h, anchor), mon)) => {
            let img = note_failure("scroll", scroll::capture(scroll::Target::Window(h, anchor)))?;
            note_failure("capture", shoot(Source::Image(img), mon, None))
        }
        Some((overlay::Selection::ScrollRegion(r, m, anchor), mon)) => {
            let img = note_failure(
                "scroll",
                scroll::capture(scroll::Target::Region(r, m, anchor)),
            )?;
            note_failure("capture", shoot(Source::Image(img), mon, None))
        }
        // Consumed by the loop in shoot_overlay, so arriving here means that
        // stopped being true. Not worth panicking over, but silence would hide
        // a regression behind a capture that simply does nothing.
        Some((overlay::Selection::Delay(_), _)) => {
            diagnostics::log("delay reached the dispatcher; capture skipped");
            Ok(())
        }
        None => {
            eprintln!("cancelled");
            Ok(())
        }
    }
}

/// Ctrl+Alt+S flow: instant, zero-touch on the active window.
fn shoot_active() -> Result<()> {
    let fg = window::external_foreground().context("No active app window to capture")?;
    shoot_active_window(fg)
}

fn shoot_active_window(fg: HWND) -> Result<()> {
    let mon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY) };
    note_failure(
        "capture",
        shoot(
            Source::Window {
                hwnd: fg,
                frozen: None,
                delayed: false,
            },
            mon,
            None,
        ),
    )
}

/// Whether each configured shortcut is currently unavailable. Settings reads
/// these to say so, since a shortcut another app already owns is otherwise
/// indistinguishable from one that simply does nothing.
static CAPTURE_HOTKEY_TAKEN: AtomicBool = AtomicBool::new(false);
static SCREEN_HOTKEY_TAKEN: AtomicBool = AtomicBool::new(false);

/// Whether the screen (`true`) or active-window shortcut is set but owned by
/// another app.
pub fn shortcut_taken(screen: bool) -> bool {
    if screen {
        SCREEN_HOTKEY_TAKEN.load(Ordering::Relaxed)
    } else {
        CAPTURE_HOTKEY_TAKEN.load(Ordering::Relaxed)
    }
}

/// Without this a held shortcut auto-repeats, and a repeat that lands after
/// the picker opens reads as a retake.
const MOD_NOREPEAT: windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS =
    windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS(0x4000);

/// Register one configured shortcut, recording whether it was unavailable.
/// Never fatal: a shortcut another app owns must not stop the resident.
fn register_shortcut(id: i32, hotkey: Option<hotkey::Hotkey>, taken: &AtomicBool) -> bool {
    unsafe {
        let _ = UnregisterHotKey(None, id);
    }
    let unavailable = match hotkey {
        Some(hotkey) => unsafe {
            RegisterHotKey(None, id, hotkey.modifiers | MOD_NOREPEAT, hotkey.vk).is_err()
        },
        // Unbound on purpose is not the same as unavailable.
        None => false,
    };
    taken.store(unavailable, Ordering::Relaxed);
    !unavailable
}

/// Re-register both shortcuts after Settings changes one, reporting whether
/// both are actually available.
///
/// Safe to call from Settings because `settings::open` runs on the resident's
/// message loop, and `RegisterHotKey(None, ..)` binds to the calling thread,
/// so this is the same thread that holds the existing registration. The
/// standalone `--settings` process is the exception: it has no hotkeys of its
/// own to rebind, exactly as the PrtScn toggle already behaves there.
pub fn rebind_capture_hotkey() -> bool {
    let cfg = Config::load();
    let window = register_shortcut(HOTKEY_ID, cfg.capture_hotkey(), &CAPTURE_HOTKEY_TAKEN);
    let screen = register_shortcut(HOTKEY_ID_SCREEN, cfg.screen_hotkey(), &SCREEN_HOTKEY_TAKEN);
    if !window || !screen {
        diagnostics::log("new capture shortcut already owned by another app");
    }
    window && screen
}

fn enable_capture_hotkeys() -> Result<bool> {
    // Never fatal. This used to be `?`, so a shortcut another app already
    // owned propagated out of run_app, and because the binary is a windows
    // subsystem app with no console, main's eprintln went nowhere: Matteshot
    // exited at launch with no tray icon and no message. It also aborted
    // before PrtScn was acquired, so one collision cost every hotkey and left
    // the user no way into Settings to change it.
    let cfg = Config::load();
    // Both are attempted: one shortcut being taken must not cost the other.
    let window = register_shortcut(HOTKEY_ID, cfg.capture_hotkey(), &CAPTURE_HOTKEY_TAKEN);
    let screen = register_shortcut(HOTKEY_ID_SCREEN, cfg.screen_hotkey(), &SCREEN_HOTKEY_TAKEN);
    if !window || !screen {
        diagnostics::log("capture shortcut already owned by another app");
    }

    if !prtscn::preferred() {
        return Ok(false);
    }
    Ok(matches!(
        prtscn::acquire(HOTKEY_ID_PRTSCN, true),
        prtscn::Acquire::Taken | prtscn::Acquire::TakenAfterToggle
    ))
}

fn disable_capture_hotkeys(_restore_windows_prtscn: bool) {
    unsafe {
        let _ = UnregisterHotKey(None, HOTKEY_ID);
        let _ = UnregisterHotKey(None, HOTKEY_ID_SCREEN);
    }
    // release() puts HKCU back only if we flipped it. The old `true` path
    // wrote PrintScreenKeyForSnippingEnabled=1 even when the LL hook never
    // touched the value, which is SBS-1050.
    prtscn::release(HOTKEY_ID_PRTSCN);
}

fn run_app() -> Result<()> {
    let guard = match claim_resident_slot() {
        Ok(guard) => guard,
        Err(error) => {
            // CreateMutexW itself failed — nothing is held yet, but this is
            // exactly the silent exit the dialog exists for.
            report_resident_failure(&error, false);
            return Err(error);
        }
    };
    let Some(_resident_guard) = guard else {
        // A shortcut or autostart race should never create a second tray app
        // that competes for PrtScn. Make an intentional second launch useful
        // by opening Settings on the established resident.
        for _ in 0..20 {
            if tray::request_existing_settings() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        diagnostics::log("duplicate launch routed to resident");
        return Ok(());
    };
    let result = run_resident();
    // --quit posts WM_CLOSE and the loop returns Ok. release() must still
    // run: it puts HKCU back only if we flipped it (SBS-1050). Uninstall
    // used to follow --quit with --restore-printscreen, which wrote 1 in
    // a new process and undid a prior-off (SBS-1072).
    disable_capture_hotkeys(true);
    if let Err(error) = &result {
        // Reported here, not in main: the resident mutex is still held, so
        // nothing races into the slot while the dialog is up, and the tray
        // (if it ever existed) has already destroyed its window on the way
        // out of run_resident, so the dialog's message pump has no freed
        // state to reach. Hand the capture hooks back first — "start
        // Matteshot again" has to be able to take them.
        report_resident_failure(error, RESIDENT_READY.load(Ordering::Relaxed));
    }
    result
}

/// `Some` when this process now owns the single-resident slot, `None` when
/// another resident holds it. A resident that is on its way out still owns
/// the slot for a moment — an update restarts the app the instant the
/// installer finishes — so give the previous process time to release before
/// deciding a resident is really there; otherwise the relaunch hands off to a
/// corpse and exits, leaving the user with no tray app and no PrtScn.
fn claim_resident_slot() -> Result<Option<state_lock::ProcessMutex>> {
    let mut guard = state_lock::try_process_mutex("Local\\Matteshot.Resident.Process")?;
    if guard.is_none() {
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            guard = state_lock::try_process_mutex("Local\\Matteshot.Resident.Process")?;
            if guard.is_some() {
                diagnostics::log("resident slot claimed after the previous process exited");
                break;
            }
        }
    }
    Ok(guard)
}

/// Everything after the resident slot is ours: hotkeys, the tray, and the
/// message loop. Owns the `Tray` for its whole lifetime, so an error
/// anywhere in here drops it — and its window — before `run_app` reports.
fn run_resident() -> Result<()> {
    let config = Config::load();
    let cleaned = output::cleanup_stale_video_partials(&config.video_dir())
        + output::cleanup_stale_png_partials(&config.save_dir());
    if cleaned > 0 {
        diagnostics::log(&format!("recovered stale partials count={cleaned}"));
    }
    capture::warmup();
    prtscn::set_preferred(Config::load().capture_prtscn);
    let prtscn_ours = enable_capture_hotkeys()?;
    diagnostics::log(if prtscn_ours {
        "prtscn acquired at startup"
    } else {
        "prtscn NOT acquired at startup; see the tray menu"
    });

    let mut tray = tray::Tray::create()?;
    // Cheap and idempotent, but it has to run before anything reads the
    // autostart state, or the tray menu shows the box unchecked for someone
    // whose old Run value is still the thing starting Matteshot.
    tray::migrate_autostart_from_run_key();
    // A shortcut another app owns used to be fatal and silent. It is survivable
    // now, but survivable and unexplained is its own trap: the user presses the
    // key, nothing happens, and nothing ever says why. PrtScn and the tray are
    // unaffected, so this is the only place that can tell them.
    let unavailable = if shortcut_taken(false) {
        Config::load().capture_hotkey()
    } else if shortcut_taken(true) {
        Config::load().screen_hotkey()
    } else {
        None
    };
    if unavailable.is_some() {
        // Canonical spelling, not whatever was typed, so "alt+ctrl+s" in the
        // config file still reads as Ctrl+Alt+S here.
        let configured = hotkey::label(unavailable);
        tray.notify(
            "Capture shortcut unavailable",
            &format!(
                "{configured} is already used by another app. \
                 PrtScn still works. Pick a different shortcut in Settings."
            ),
        );
    }
    diagnostics::log(if tray::autostart_enabled() {
        "autostart enabled at startup"
    } else {
        "autostart disabled at startup"
    });
    eprintln!(
        "matteshot: ready — PrtScn {} | Ctrl+Alt+S = active window",
        if prtscn_ours {
            "= capture overlay"
        } else {
            "not held (see tray menu)"
        }
    );
    diagnostics::log("resident ready");
    RESIDENT_READY.store(true, Ordering::Relaxed);

    // First run: show the core loop before the app disappears into the tray.
    // This is non-modal, so PrtScn and tray commands remain live.
    let cfg = Config::load();
    if !cfg.onboarded {
        if let Err(error) = welcome::open_first_run() {
            diagnostics::log("welcome window failed");
            eprintln!("welcome: {error:#}");
            tray.notify(
                "Matteshot is ready",
                "Press PrtScn to capture. Right-click the tray icon for settings.",
            );
            let _ = Config::update(|cfg| cfg.onboarded = true);
        }
    }
    update::start(tray.hwnd);

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_HOTKEY {
                let id = msg.wParam.0 as i32;
                let result = match id {
                    // A Settings chip recording a new shortcut gets the
                    // press instead of a capture running.
                    HOTKEY_ID_SCREEN | HOTKEY_ID
                        if settings::take_recorded_hotkey(id == HOTKEY_ID) =>
                    {
                        Ok(())
                    }
                    HOTKEY_ID_PRTSCN | HOTKEY_ID_SCREEN => shoot_overlay(),
                    HOTKEY_ID => shoot_active(),
                    _ => Ok(()),
                };
                if let Err(e) = result {
                    eprintln!("error: {e:#}");
                    error_box(&format!("Capture failed: {e:#}"));
                }
            }
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            DispatchMessageW(&msg);

            if let Some(action) = welcome::take_action() {
                let result = match action {
                    welcome::Action::Capture => shoot_overlay(),
                    welcome::Action::Settings => settings::open(),
                };
                if let Err(error) = result {
                    eprintln!("welcome action: {error:#}");
                    error_box(&format!("{error:#}"));
                }
            }

            // A timer message reaches this loop every 250 ms. If Windows or
            // another exiting instance briefly owned PrtScn during startup,
            // recover automatically instead of believing a failed one-shot
            // registration succeeded forever.
            if prtscn::preferred() && !prtscn::owns_key() && prtscn::take(HOTKEY_ID_PRTSCN) {
                settings::refresh();
            }

            if let Some(action) = tray.take_action() {
                let result = match action {
                    tray::Action::Capture => shoot_overlay(),
                    // The countdown exists so a menu can be opened during it,
                    // so the tray popup must be gone before it starts; the
                    // action is already deferred until the popup dismisses.
                    tray::Action::CaptureDelayed => {
                        let seconds = Config::load().capture_delay_secs;
                        if note_failure("delay", delay::countdown(seconds))? {
                            shoot_overlay()
                        } else {
                            Ok(())
                        }
                    }
                    tray::Action::CaptureActive => tray
                        .active_window()
                        .context("No active app window to capture")
                        .and_then(shoot_active_window),
                    tray::Action::OpenFolder => {
                        output::open_folder(&Config::load().save_dir());
                        Ok(())
                    }
                    tray::Action::OpenVideos => {
                        output::open_folder(&Config::load().video_dir());
                        Ok(())
                    }
                    tray::Action::History => history::open(),
                    tray::Action::Settings => settings::open(),
                    tray::Action::OpenUpdate => {
                        // Prefer an installer we have already downloaded and
                        // proved is ours; the download page is the fallback
                        // when staging never happened or failed.
                        match tray.update_version().map(|v| installer::staged_path(&v)) {
                            Some(staged) if installer::is_ready_to_launch(&staged) => {
                                // Re-check before the balloon. A file that is
                                // merely still in %TEMP% is not ours (SBS-911).
                                // Do not `?`: a failed re-check must open the
                                // download page, not surface as a tray error.
                                if let Err(error) = installer::verify_still_ours(&staged) {
                                    crate::diagnostics::log(&format!(
                                        "staged installer re-check failed: {error:#}"
                                    ));
                                    if let Some(url) = tray.update_url() {
                                        output::open_url(&url);
                                    }
                                } else {
                                    tray.notify(
                                        "Matteshot is updating",
                                        "Installing now. Matteshot will restart on its own.",
                                    );
                                    std::thread::sleep(std::time::Duration::from_millis(1200));
                                    if let Err(error) = installer::launch(&staged) {
                                        crate::diagnostics::log(&format!(
                                            "staged installer launch failed: {error:#}"
                                        ));
                                        if let Some(url) = tray.update_url() {
                                            output::open_url(&url);
                                        }
                                    }
                                }
                            }
                            _ => {
                                if let Some(url) = tray.update_url() {
                                    output::open_url(&url);
                                }
                            }
                        }
                        Ok(())
                    }
                    tray::Action::Quit => {
                        diagnostics::log("resident quit requested");
                        if record::late_finalize_outstanding() {
                            // Owned and topmost: the wait below can hold the
                            // thread for 15 minutes, and an unowned box can
                            // open behind the foreground app, which reads as
                            // a hang with no visible prompt.
                            MessageBoxW(
                                Some(tray.hwnd),
                                w!("A recording is still finishing. Matteshot will quit when it is done."),
                                w!("Matteshot"),
                                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
                            );
                            if !record::wait_until_late_finalize_idle(record::LATE_FINALIZE_BOUND) {
                                bail!("the recorder is still busy; finish or cancel the current operation and try again");
                            }
                        }
                        tray.remove();
                        tray::Tray::quit();
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    eprintln!("error: {e:#}");
                    error_box(&format!("{e:#}"));
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    // Declared first so it drops last: the cached capture devices must be
    // released before process teardown starts (see capture::CacheGuard).
    let _capture_cache = capture::CacheGuard;
    unsafe {
        // STA: the folder picker (IFileDialog) requires it; WGC's
        // free-threaded frame pool is unaffected.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    theme::enable_dark_menus();
    diagnostics::init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--take-printscreen") => {
            if prtscn::set_snipping_binding(false).is_ok() {
                eprintln!("PrtScn unbound from Snipping Tool. Matteshot will grab it while running. Undo: matteshot --restore-printscreen");
            }
            Ok(())
        }
        Some("--restore-printscreen") => {
            // Explicit user undo: write 1. Must not run from uninstall after
            // --quit — that is a new process with no prior, so this force-
            // enables Snipping for anyone who had it off (SBS-1072).
            prtscn::set_snipping_binding(true)?;
            eprintln!("PrtScn re-bound to Snipping Tool.");
            Ok(())
        }
        Some("--quit") => request_graceful_shutdown(),
        Some(_) => probes::run(&args),
        None => run_app(),
    };

    if let Err(e) = &result {
        // The CLI probes run from a console, so this is where their errors
        // belong. The resident has no console; its failure was shown above.
        eprintln!("error: {e:#}");
    }
    result
}

/// Flipped once the tray exists and the resident is usable. `run_app` can
/// still fail after that (a `?` on the message-loop side), and that is a
/// running app stopping, not a startup that never happened — the dialog and
/// the diagnostic event both say which.
static RESIDENT_READY: AtomicBool = AtomicBool::new(false);

/// The resident is a windows-subsystem process: nothing it prints is ever
/// seen. When `run_app` fails, the app used to just not be there — no tray
/// icon, no PrtScn, and nothing to say why. Show one dialog the user can act
/// on, and leave one diagnostic event behind it. Every other mode (`--once`,
/// the probes) is a console flow and keeps stderr.
fn report_resident_failure(error: &anyhow::Error, was_running: bool) {
    let message = startup_failure_message(error);
    let (event, operation, title) = resident_failure_wording(was_running);
    diagnostics::log(&format!(
        "{event}: {}",
        without_paths(&format!("{error:#}"))
    ));
    diagnostics::log_failure(operation, error);
    let title = HSTRING::from(title);
    let text = HSTRING::from(message.as_str());
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

/// (diagnostic event, failure operation, dialog title) for a resident that
/// failed before it was usable versus one that was running and stopped.
fn resident_failure_wording(was_running: bool) -> (&'static str, &'static str, &'static str) {
    if was_running {
        (
            "resident stopped",
            "resident",
            "Matteshot stopped unexpectedly",
        )
    } else {
        (
            "resident startup failed",
            "startup",
            "Matteshot could not start",
        )
    }
}

/// What the dialog says: a plain reason and the one thing to try, chosen from
/// the failure's own context. The technical detail follows, scrubbed of local
/// paths — the dialog is on the user's own screen, but its text gets pasted
/// into support mail as-is, so it carries no user names or folders.
fn startup_failure_message(error: &anyhow::Error) -> String {
    let detail = without_paths(&format!("{error:#}"));
    let lower = detail.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    // Exact contexts, not loose words: "create resident mutex" is
    // CreateMutexW itself failing (a second copy takes a different, silent
    // path), and "create state mutex" is a state-file lock, which has nothing
    // to do with a stuck copy.
    let advice = if has(&["create resident mutex"]) {
        "Windows refused Matteshot's start-up lock. Sign out and back in, then start Matteshot again."
    } else if has(&["create tray window", "notify icon", "shell_notifyicon"]) {
        "Windows did not let Matteshot create its tray icon. Restart Windows Explorer, or sign out and back in, then start Matteshot again."
    } else if has(&[
        "application data",
        "app data",
        "data directory",
        "create directory",
    ]) {
        "Matteshot could not use its application data folder. Check that your AppData folder is writable, then start Matteshot again."
    } else if has(&["access is denied", "access denied", "permission"]) {
        "Windows denied Matteshot something it needs. Start Matteshot again; if that fails, try once as administrator to see the cause."
    } else {
        "Start Matteshot again. If this keeps happening, report it at github.com/btsouth/matteshot/issues with this message."
    };
    format!("{advice}\n\nDetail: {detail}\n\nThe diagnostics log has more (Settings > Diagnostics, or %LOCALAPPDATA%\\Matteshot\\matteshot.log).")
}

#[cfg(test)]
mod startup_failure_tests {
    use super::{resident_failure_wording, startup_failure_message, without_paths};

    fn injected(context: &'static str, root: &'static str) -> anyhow::Error {
        anyhow::anyhow!(root).context(context)
    }

    #[test]
    fn each_startup_failure_gets_its_own_actionable_advice() {
        // The three initializations that can fail before the tray exists.
        let mutex = injected("create resident mutex", "Access is denied. (0x80070005)");
        let tray = injected("create tray window", "Not enough quota (0x800705AD)");
        let app_data = injected(
            "Windows has no application data directory",
            "C:\\Users\\tyler\\AppData\\Roaming was not found",
        );

        let mutex_text = startup_failure_message(&mutex);
        assert!(mutex_text.contains("start-up lock"), "{mutex_text}");
        let tray_text = startup_failure_message(&tray);
        assert!(tray_text.contains("tray icon"), "{tray_text}");
        let app_data_text = startup_failure_message(&app_data);
        assert!(app_data_text.contains("AppData folder"), "{app_data_text}");

        // Every message names the way back in, and carries the detail.
        for text in [&mutex_text, &tray_text, &app_data_text] {
            assert!(text.contains("start Matteshot again"), "{text}");
            assert!(text.contains("Detail: "), "{text}");
        }
        // The default still tells the user what to do.
        let unknown = startup_failure_message(&anyhow::anyhow!("something odd"));
        assert!(
            unknown.contains("github.com/btsouth/matteshot/issues"),
            "{unknown}"
        );
    }

    #[test]
    fn advice_matches_exact_contexts_not_loose_words() {
        // A state-file lock is a mutex too, but a stuck copy has nothing to
        // do with it: this is an access problem and says so.
        let state_lock = injected("create state mutex", "Access is denied. (0x80070005)");
        let text = startup_failure_message(&state_lock);
        assert!(!text.contains("start-up lock"), "{text}");
        assert!(!text.contains("Task Manager"), "{text}");
        assert!(text.contains("denied"), "{text}");

        // "config" alone is not the application data folder.
        let config = anyhow::anyhow!("invalid config value for capture_hotkey");
        let text = startup_failure_message(&config);
        assert!(!text.contains("AppData folder"), "{text}");

        // A module-handle failure is not a tray-icon failure.
        let module = injected(
            "resolve module handle",
            "The specified module could not be found.",
        );
        let text = startup_failure_message(&module);
        assert!(!text.contains("tray icon"), "{text}");
    }

    #[test]
    fn a_stopped_resident_and_a_failed_startup_are_worded_apart() {
        let (event, operation, title) = resident_failure_wording(false);
        assert_eq!(event, "resident startup failed");
        assert_eq!(operation, "startup");
        assert_eq!(title, "Matteshot could not start");
        let (event, operation, title) = resident_failure_wording(true);
        assert_eq!(event, "resident stopped");
        assert_eq!(operation, "resident");
        assert_eq!(title, "Matteshot stopped unexpectedly");
    }

    #[test]
    fn a_startup_failure_message_carries_no_local_paths() {
        let error = anyhow::anyhow!("open C:\\Users\\tyler\\AppData\\Local\\Matteshot\\state.json")
            .context("read \\\\server\\share\\config.json")
            .context("Windows has no application data directory");
        let text = startup_failure_message(&error);
        assert!(!text.contains("tyler"), "{text}");
        assert!(!text.contains("C:\\Users"), "{text}");
        assert!(!text.contains("\\\\server"), "{text}");
        assert!(text.contains("<path>"), "{text}");
    }

    #[test]
    fn path_scrubbing_leaves_ordinary_text_alone() {
        assert_eq!(
            without_paths("create resident mutex: Access is denied."),
            "create resident mutex: Access is denied."
        );
        assert_eq!(without_paths("ratio 3:4 stays"), "ratio 3:4 stays");
        assert_eq!(
            without_paths("(0x80070005) at 12:30"),
            "(0x80070005) at 12:30"
        );
        assert_eq!(
            without_paths("saved to D:\\Captures\\shot.png, then failed"),
            "saved to <path>, then failed"
        );
        assert_eq!(
            without_paths("share \\\\nas\\media\\clip.mp4 locked"),
            "share <path> locked"
        );
        assert_eq!(
            without_paths("unicode ünïcode C:/x/y end"),
            "unicode ünïcode <path> end"
        );
    }

    #[test]
    fn path_scrubbing_swallows_spaces_inside_a_path() {
        assert_eq!(
            without_paths("open C:\\Users\\John Doe\\AppData\\Local\\x.json was not found"),
            "open <path> was not found"
        );
        assert_eq!(
            without_paths("C:\\Program Files (x86)\\Matteshot\\matteshot.exe failed to start"),
            "<path> failed to start"
        );
        assert_eq!(
            without_paths("read C:\\Users\\Jane Q Public\\a.txt: Access is denied."),
            "read <path>: Access is denied."
        );
        assert_eq!(
            without_paths("share \\\\nas\\my share\\clip.mp4 locked"),
            "share <path> locked"
        );
        // Two paths in one sentence stay two paths.
        assert_eq!(
            without_paths("copy C:\\a b\\c.txt to D:\\d e\\f.txt, then retry"),
            "copy <path> to <path>, then retry"
        );
        // Extended-length and device paths carry the drive colon inside.
        assert_eq!(
            without_paths("open \\\\?\\C:\\Users\\John Doe\\x.json failed"),
            "open <path> failed"
        );
        assert_eq!(
            without_paths("open \\\\.\\C:\\Users\\tyler\\x.json: Access is denied."),
            "open <path>: Access is denied."
        );
    }
}

#[cfg(test)]
mod window_pixels_tests {
    use super::{preview_max_for, window_pixels, WindowPixels, PREVIEW_MAX};

    #[test]
    fn picker_previews_follow_the_monitor_scale_up_to_double() {
        assert_eq!(preview_max_for(1.0), PREVIEW_MAX);
        assert_eq!(preview_max_for(1.5), 720);
        assert_eq!(preview_max_for(2.0), 960);
        // Bounded both ways: never smaller than the 100% size, never more
        // than four times the pixels.
        assert_eq!(preview_max_for(3.0), 960);
        assert_eq!(preview_max_for(0.5), PREVIEW_MAX);
    }

    #[test]
    fn a_delayed_window_pick_keeps_the_frozen_frame() {
        // The menu the countdown waited for exists only in the freeze. A
        // live frame of the window is taken after the overlay closed it.
        assert_eq!(window_pixels(true, true), WindowPixels::Frozen);
    }

    #[test]
    fn an_ordinary_window_pick_prefers_a_live_frame() {
        // Live WGC gives a clean, unoccluded window; the freeze is only the
        // fallback for surfaces WGC rejects.
        assert_eq!(window_pixels(true, false), WindowPixels::LiveThenFrozen);
    }

    #[test]
    fn without_a_freeze_the_window_is_captured_live() {
        // The active-window shortcut and the CLI have no overlay freeze.
        assert_eq!(window_pixels(false, false), WindowPixels::Live);
        assert_eq!(window_pixels(false, true), WindowPixels::Live);
    }
}

#[cfg(test)]
mod repo_hygiene_tests {
    /// A rebase that leaves conflict markers in a file nothing compiles or
    /// reads — README.md, a workflow, an .iss — still passes every other
    /// test and every lint. One shipped to review that way. This is cheap
    /// and catches it before CI goes green on a broken merge.
    #[test]
    fn no_tracked_text_file_has_merge_conflict_markers() {
        // Built at runtime so this file cannot match its own needles.
        let open = "<".repeat(7);
        let close = ">".repeat(7);
        let mut offenders = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    // Build output and git internals are not ours to police.
                    if !matches!(name.as_str(), "target" | ".git" | "Output") {
                        stack.push(path);
                    }
                    continue;
                }
                let text_file = matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("rs" | "md" | "ps1" | "toml" | "json" | "iss" | "yml" | "yaml")
                );
                if !text_file {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                // Only the marker plus whitespace: git always writes both of
                // these, and neither is valid in any of these formats. The
                // `=======` separator is skipped because a 7-character setext
                // heading underline in Markdown is legitimate.
                let conflicted = text.lines().any(|line| {
                    [&open, &close].iter().any(|marker| {
                        line.strip_prefix(marker.as_str())
                            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
                    })
                });
                if conflicted {
                    offenders.push(path.display().to_string());
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "unresolved merge conflict markers in: {offenders:?}"
        );
    }
}
