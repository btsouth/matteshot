//! Small, bounded, privacy-safe lifecycle log and support report.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use winreg::enums::HKEY_LOCAL_MACHINE;
use winreg::RegKey;

const MAX_LOG_BYTES: u64 = 512 * 1024;
const RECENT_LINES: usize = 60;
const LOG_MUTEX: &str = "Local\\Matteshot.Diagnostics.Log";

fn log_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("Matteshot").join("matteshot.log"))
}

/// One log line: paths out, then control characters, then the length cap.
///
/// Every line goes through the path scrub, not only the ones a call site
/// remembered to scrub. Error text formatted with `{error:#}` carries the
/// full path of whatever file it failed on, and this log is replayed into
/// the report people are told is safe to paste into a public issue.
fn clean_event(event: &str) -> String {
    without_paths(event)
        .chars()
        .map(|character| {
            if matches!(character, '\r' | '\n' | '\t') {
                ' '
            } else {
                character
            }
        })
        .take(500)
        .collect()
}

/// Drop anything shaped like a local file system path — a drive-letter path,
/// a UNC path — so a folder or user name never rides along in text that is
/// pasted into support mail or replayed into the shared support report.
/// Windows paths contain spaces ("C:\\Users\\John Doe\\…", "Program Files"),
/// so a space ends the path only when none of the next few words carries
/// another separator; over-scrubbing a word is fine, leaking a name is not.
pub fn without_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let drive = word_start
            && i + 2 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/');
        let unc = word_start && bytes[i..].starts_with(b"\\\\");
        if drive || unc {
            out.push_str("<path>");
            i += if drive { 3 } else { 2 };
            loop {
                match bytes.get(i) {
                    None | Some(b'"' | b'\'' | b',' | b';' | b'\n' | b'\r') => break,
                    // "x.txt: Access is denied" ends the path; the drive colon
                    // inside an extended path ("\\\\?\\C:\\Users\\…") does not.
                    Some(b':') if !separator_follows(bytes, i + 1) => break,
                    Some(b' ') if !path_continues_after_space(&bytes[i + 1..]) => break,
                    Some(_) => i += 1,
                }
            }
            continue;
        }
        // Advance one whole char, not one byte, so multibyte text survives.
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// After a space inside a suspected path: does one of the next three words
/// (before any hard delimiter) carry a separator? "John Doe\\AppData" and
/// "Program Files (x86)\\Matteshot" continue; "shot.png was not found" stops.
fn separator_follows(bytes: &[u8], at: usize) -> bool {
    matches!(bytes.get(at), Some(b'\\' | b'/'))
}

fn path_continues_after_space(rest: &[u8]) -> bool {
    let mut words = 0;
    let mut in_word = false;
    for &byte in rest {
        match byte {
            // A colon here is either punctuation or the drive of a *new*
            // path ("… c.txt to D:\\…"); either way this one is over.
            b'"' | b'\'' | b',' | b';' | b':' | b'\n' | b'\r' => return false,
            b' ' => {
                if in_word {
                    words += 1;
                    in_word = false;
                    if words == 3 {
                        return false;
                    }
                }
            }
            b'\\' | b'/' => return true,
            _ => in_word = true,
        }
    }
    false
}

pub fn log(event: &str) {
    let Some(path) = log_path() else { return };
    let _guard = crate::state_lock::lock(LOG_MUTEX).ok();
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    if std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= MAX_LOG_BYTES) {
        let old = path.with_extension("log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, old);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = writeln!(
        file,
        "{} {}",
        jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%:z"),
        clean_event(event)
    );
}

/// Classify a failure into a fixed label. The label is all that gets logged:
/// error text can carry a window title or a path, and the log is replayed
/// into the support report people paste into public issues.
pub fn failure_kind(error: &anyhow::Error) -> &'static str {
    let text = format!("{error:#}").to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));

    if has(&["cancel", "aborted"]) {
        "cancelled"
    } else if has(&[
        "access is denied",
        "access denied",
        "permission",
        "privilege",
        "0x80070005",
    ]) {
        "access_denied"
    } else if has(&["signature", "checksum", "sha-256", "sha256", "not trusted"]) {
        "verification"
    } else if has(&["timed out", "timeout"]) {
        "timeout"
    } else if has(&["winhttp", "connect", "network", "dns", "http ", "resolve"]) {
        "network"
    } else if has(&["clipboard"]) {
        "clipboard"
    } else if has(&[
        "media foundation",
        "encoder",
        "aac",
        "h.264",
        "mfstartup",
        "no video stream",
    ]) {
        "encoder"
    } else if has(&[
        "graphics capture",
        "wgc",
        "dwm",
        "d3d",
        "direct3d",
        "adapter",
        "surface",
    ]) {
        "capture_unavailable"
    // Before the disk bucket: "no such file or directory" contains both "file"
    // and "directory", so checking disk first would swallow every not-found
    // and leave that bucket permanently empty.
    } else if has(&[
        "not found",
        "not be found",
        "does not exist",
        "missing",
        "no such",
        "cannot find",
    ]) {
        "not_found"
    } else if has(&[
        "disk",
        "space",
        "write",
        "create ",
        "open ",
        "file",
        "directory",
        "io error",
    ]) {
        "disk"
    } else {
        "other"
    }
}

/// Note in the local log that `operation` failed, with a classified reason
/// and nothing else. Nothing leaves the machine.
pub fn log_failure(operation: &'static str, error: &anyhow::Error) {
    log(&format!(
        "failure operation={operation} kind={}",
        failure_kind(error)
    ));
}

/// Where a panic happened, without the build machine's directories.
///
/// A panic inside a dependency reports an absolute path into the cargo
/// registry, which the log's path scrub would reduce to nothing. The last
/// three components (crate, `src`, file) say where it was and name no one.
fn panic_location(file: &str, line: u32) -> String {
    let parts: Vec<&str> = file
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let tail = parts[parts.len().saturating_sub(3)..].join("/");
    format!("{tail}:{line}")
}

pub fn init() {
    log(&format!("app start version={}", env!("CARGO_PKG_VERSION")));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| panic_location(location.file(), location.line()))
            .unwrap_or_else(|| "unknown".into());
        log(&format!("panic location={location}"));
        previous(info);
    }));
}

fn windows_version() -> String {
    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
    else {
        return "Windows (version unavailable)".into();
    };
    let product: String = key
        .get_value("ProductName")
        .unwrap_or_else(|_| "Windows".into());
    let display: String = key.get_value("DisplayVersion").unwrap_or_default();
    let build: String = key.get_value("CurrentBuild").unwrap_or_default();
    let ubr: u32 = key.get_value("UBR").unwrap_or_default();
    format!("{product} {display} build {build}.{ubr}")
}

fn recent_events_from(contents: &str) -> String {
    let lines: Vec<_> = contents.lines().collect();
    lines[lines.len().saturating_sub(RECENT_LINES)..]
        .iter()
        .map(|line| without_paths(line))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn recent_events() -> String {
    let Some(path) = log_path() else {
        return "unavailable".into();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return "none".into();
    };
    recent_events_from(&contents)
}

/// Contains no account name, machine name, capture title, or save path. It is
/// safe to paste into a public issue after reviewing it.
pub fn report() -> String {
    let config = crate::config::Config::load();
    let save_location = if config.save_dir.is_some() {
        "custom"
    } else {
        "default"
    };
    let video_location = if config.video_dir.is_some() {
        "custom"
    } else {
        "default"
    };
    let (downs, ups, saved) = crate::prtscn::hook_health();
    format!(
        "Matteshot diagnostics\r\n\
         Version: {}\r\n\
         OS: {}\r\n\
         PrtScn preferred: {}\r\n\
         PrtScn owned: {}\r\n\
         PrtScn hook: {} down / {} up seen, {} presses saved from a lost key-up\r\n\
         Capture folder: {}\r\n\
         Video folder: {}\r\n\
         Recording audio: {}\r\n\
         Recording frame rate: {}\r\n\
         Recording GIF: {}\r\n\
         Export scale: {}x\r\n\r\n\
         Recent lifecycle events:\r\n{}",
        env!("CARGO_PKG_VERSION"),
        windows_version(),
        crate::prtscn::preferred(),
        crate::prtscn::owns_key(),
        downs,
        ups,
        saved,
        save_location,
        video_location,
        config.record_audio,
        recording_frame_rate(&config),
        config.record_gif,
        config.export_scale,
        recent_events()
    )
}

fn recording_frame_rate(config: &crate::config::Config) -> String {
    let safe = config.record_fps();
    if safe == config.record_fps {
        format!("{safe} FPS")
    } else {
        format!("{safe} FPS (raw {})", config.record_fps)
    }
}

pub fn copy_report() -> Result<()> {
    crate::output::text_to_clipboard(&report()).context("copy diagnostics")?;
    log("diagnostics copied");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_cleanup_keeps_the_log_one_line() {
        assert_eq!(clean_event("one\r\ntwo\tthree"), "one  two three");
    }

    #[test]
    fn a_logged_error_never_carries_a_file_path() {
        // What the export validator's error looked like when the partial
        // vanished: the full path of a file under the user's profile, in a
        // log the report promises holds no account name or save path.
        let line = clean_event(
            "export validation unavailable: read video metadata for C:\\Users\\Jane Doe\\Videos\\Matteshot\\clip 2026-11-29.mp4.partial: The system cannot find the file specified. (os error 2); partial kept for recovery on the next start",
        );
        assert!(!line.contains("Jane"), "{line}");
        assert!(!line.contains("Users"), "{line}");
        assert!(!line.contains("clip"), "{line}");
        assert!(line.starts_with("export validation unavailable: read video metadata for <path>"));
        // The part that helps diagnose it is still there.
        assert!(line.contains("The system cannot find the file specified. (os error 2)"));
        assert!(line.ends_with("partial kept for recovery on the next start"));

        let unc = clean_event("staged installer re-check failed: open \\\\nas\\home\\tyler\\setup.exe: Access is denied.");
        assert!(!unc.contains("tyler") && !unc.contains("nas"), "{unc}");
        assert!(unc.contains("Access is denied."));
    }

    #[test]
    fn the_scrub_takes_paths_and_leaves_what_only_looks_like_one() {
        // A URL has a letter, a colon and a slash too, but mid-word.
        assert_eq!(
            without_paths("update check https://matteshot.app/release.json failed"),
            "update check https://matteshot.app/release.json failed"
        );
        // A drive letter with nothing after it is not a path, and must not
        // be read past the end of the line.
        assert_eq!(without_paths("no such drive C:"), "no such drive C:");
        assert_eq!(without_paths("C:"), "C:");
        // A path ends at the space after it. A slash several words later
        // belongs to the sentence, not to the path.
        assert_eq!(
            without_paths("saved C:\\out\\a.png then opened it and/or copied it"),
            "saved <path> then opened it and/or copied it"
        );
        assert_eq!(
            without_paths("wrote D:\\a.txt   and   then   much   later   x/y"),
            "wrote <path>   and   then   much   later   x/y"
        );
    }

    #[test]
    fn ordinary_lifecycle_lines_are_logged_unchanged() {
        for line in [
            "app start version=0.21.1",
            "overlay visible freeze_ms=41 total_ms=77",
            "recording start target=window audio=system gif=false fps=30",
            "failure operation=capture kind=access-denied",
            "late recording finalized and published as Recording 2026-11-29 12:30:05.mp4",
            "panic location=src/main.rs:812",
        ] {
            assert_eq!(clean_event(line), line);
        }
    }

    #[test]
    fn a_panic_location_keeps_the_file_and_drops_the_build_machine() {
        assert_eq!(panic_location("src\\overlay.rs", 120), "src/overlay.rs:120");
        assert_eq!(panic_location("src/main.rs", 7), "src/main.rs:7");
        let registry = panic_location(
            "C:\\Users\\runneradmin\\.cargo\\registry\\src\\index.crates.io-1949cf8c6b5b557f\\image-0.25.6\\src\\lib.rs",
            44,
        );
        assert_eq!(registry, "image-0.25.6/src/lib.rs:44");
        // And what is left passes through the log's scrub intact.
        assert_eq!(
            clean_event(&format!("panic location={registry}")),
            "panic location=image-0.25.6/src/lib.rs:44"
        );
    }

    #[test]
    fn invalid_recording_rate_remains_visible_in_diagnostics() {
        let mut config = crate::config::Config::default();
        assert_eq!(recording_frame_rate(&config), "30 FPS");
        config.record_fps = 60;
        assert_eq!(recording_frame_rate(&config), "60 FPS");
        config.record_fps = 144;
        assert_eq!(recording_frame_rate(&config), "30 FPS (raw 144)");
    }

    #[test]
    fn report_labels_locations_without_exposing_paths() {
        let report = report();
        assert!(report.contains("Matteshot diagnostics"));
        assert!(report.contains("Capture folder: "));
        assert!(report.contains("Video folder: "));
    }

    #[test]
    fn report_carries_no_entitlement_line() {
        let report = report();
        let header = report
            .split("Recent lifecycle events:")
            .next()
            .expect("report has a header");
        assert!(!header.contains("License:"));
    }

    #[test]
    fn failures_classify_into_their_buckets() {
        let cases = [
            ("access is denied", "access_denied"),
            ("installer signature is not valid", "verification"),
            ("published checksum did not match", "verification"),
            ("the operation timed out", "timeout"),
            ("winhttp send request failed", "network"),
            ("open the clipboard", "clipboard"),
            ("media foundation could not start", "encoder"),
            ("graphics capture item was 0x0", "capture_unavailable"),
            ("user cancelled the export", "cancelled"),
            ("no such file or directory", "not_found"),
            ("the installer could not be found", "not_found"),
            ("save the png: disk full", "disk"),
            ("wobbling gizmo misaligned", "other"),
        ];
        for (message, expected) in cases {
            assert_eq!(
                failure_kind(&anyhow::anyhow!("{message}")),
                expected,
                "for {message:?}"
            );
        }
    }

    /// Classification reads the whole chain, so context added on the way up
    /// still lands in the right bucket.
    #[test]
    fn a_wrapped_error_is_classified_by_its_cause() {
        let wrapped = Err::<(), _>(anyhow::anyhow!("access is denied"))
            .context("save the finished matte")
            .unwrap_err();
        assert_eq!(failure_kind(&wrapped), "access_denied");
    }

    #[test]
    fn no_error_detail_ever_reaches_a_logged_kind() {
        const ALLOWED: &[&str] = &[
            "cancelled",
            "access_denied",
            "verification",
            "timeout",
            "network",
            "clipboard",
            "encoder",
            "capture_unavailable",
            "not_found",
            "disk",
            "other",
        ];
        for error in [
            anyhow::anyhow!(r"create C:\Users\someone\Pictures\Matteshot: access is denied"),
            anyhow::anyhow!("capture failed for window 'Quarterly Results - Confidential.xlsx'"),
            anyhow::anyhow!(r"save D:\clients\acme\nda-draft.png: disk full"),
            anyhow::anyhow!("something entirely new and unclassified"),
        ] {
            let kind = failure_kind(&error);
            assert!(ALLOWED.contains(&kind), "{kind:?} is not a bounded label");
        }
    }

    #[test]
    fn recent_events_scrubs_legacy_paths_when_reading() {
        let log = concat!(
            "2026-11-28T10:00:00Z read video metadata for C:\\Users\\Jane Doe\\Videos\\demo.mp4\n",
            "2026-11-28T10:00:01Z normal line\n"
        );
        let output = recent_events_from(log);
        assert!(!output.contains("Jane Doe"), "leaked username: {output}");
        assert!(output.contains("<path>"));
        assert!(output.contains("normal line"));
    }
}
