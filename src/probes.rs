//! Command-line probes and asset generators.
//!
//! None of these run in normal use. The CI probe suite (`scripts/run-probes.ps1`)
//! drives most of them against the signed binary, and a few regenerate the
//! icon and marketing assets. They live here so `main.rs` stays the app.

use crate::*;

/// Run the probe named by `args[0]`. Anything unknown is a usage error.
pub fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        // One-shot mode, mainly for testing: capture a window by title substring
        // (or the current foreground window) and exit. `--pick N` skips the
        // picker UI. `--overlay` runs the freeze-frame overlay instead.
        Some("--once") => {
            let mut hwnd = window::foreground();
            let mut pick_override = None;
            let mut use_overlay = false;
            let mut use_tweak = false;
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    "--window" => {
                        let needle = rest.next().context("--window needs a title substring")?;
                        hwnd = window::find_by_title(needle)
                            .with_context(|| format!("no visible window matching {needle:?}"))?;
                    }
                    "--pick" => {
                        let n: usize = rest
                            .next()
                            .context("--pick needs a number")?
                            .parse()
                            .context("--pick needs a number")?;
                        pick_override = Some(n.saturating_sub(1));
                    }
                    "--overlay" => use_overlay = true,
                    "--tweak" => use_tweak = true,
                    other => bail!("unknown flag {other:?}"),
                }
            }
            if use_overlay {
                shoot_overlay()
            } else if use_tweak {
                let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
                let raw = capture::capture_window(hwnd).context("capture failed")?;
                let styles = style::variants(&raw);
                let title = window::title_of(hwnd);
                tweak::open(raw, styles, 0, mon, title)?;
                // The editor no longer owns a loop of its own, so this
                // standalone probe has to pump one until the window closes.
                pump_until_closed(tweak::is_open);
                Ok(())
            } else {
                let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
                shoot(
                    Source::Window {
                        hwnd,
                        frozen: None,
                        delayed: false,
                    },
                    mon,
                    pick_override,
                )
            }
        }
        // Open several captures as tabs in one editor (testing). Each argument
        // is a window title substring.
        Some("--tweak-tabs-test") => {
            let needles: Vec<&String> = args[1..].iter().collect();
            if needles.is_empty() {
                bail!("--tweak-tabs-test needs one or more window title substrings");
            }
            for needle in needles {
                let hwnd = window::find_by_title(needle)
                    .with_context(|| format!("no visible window matching {needle:?}"))?;
                let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
                let raw = capture::capture_window(hwnd).context("capture failed")?;
                let styles = style::variants(&raw);
                let title = window::title_of(hwnd);
                eprintln!("tab: {title}");
                tweak::open(raw, styles, 0, mon, title)?;
            }
            pump_until_closed(tweak::is_open);
            Ok(())
        }
        // Warm-path capture benchmark: same window three times in-process.
        Some("--bench") => {
            let needle = args.get(1).context("--bench needs a window title substring")?;
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            let mut last = None;
            for i in 1..=3 {
                let t = std::time::Instant::now();
                let img = capture::capture_window(hwnd)?;
                eprintln!("bench {i}: {}x{} in {:?}", img.width(), img.height(), t.elapsed());
                last = Some(img);
            }
            if let Some(img) = last {
                let p = std::env::temp_dir().join("matteshot-bench.png");
                img.save(&p)?;
                eprintln!("bench: raw capture saved to {}", p.display());
            }
            Ok(())
        }
        // Headless timing of the tweak editor's preview rebuild at a range of
        // working-bitmap sizes. The editor caps its preview source and then
        // stretches it to fill the pane, so on a large monitor the picture it
        // annotates against is softer than the capture. Raising the cap costs
        // time on every rebuild, and this is what says how much.
        Some("--preview-bench") => {
            let long_edge: u32 = args
                .get(1)
                .and_then(|value| value.parse().ok())
                .unwrap_or(2862);
            preview_bench(long_edge)
        }
        // Headless timing of the multi-monitor freeze and GDI-layer path.
        // `sequential` keeps the old capture order as a local baseline.
        Some("--overlay-bench") => {
            let batched = match args.get(1).map(String::as_str) {
                None | Some("batched") => true,
                Some("sequential") => false,
                Some(other) => bail!("unknown overlay benchmark mode {other:?}"),
            };
            overlay::benchmark_freeze(batched)
        }
        // Regenerate the app icon (assets\matteshot.ico) with the product's
        // own compositing pipeline.
        Some("--icon") => {
            let outdir = std::path::PathBuf::from(args.get(1).map(String::as_str).unwrap_or("assets"));
            icon::generate(&outdir)
        }
        // Marketing/site asset generator: capture a window and export every
        // matte style as a PNG into a directory.
        Some("--assets") => {
            let needle = args.get(1).context("--assets <title substr> <outdir>")?;
            let outdir = std::path::PathBuf::from(args.get(2).context("--assets <title substr> <outdir>")?);
            std::fs::create_dir_all(&outdir)?;
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            let raw = capture::capture_window(hwnd).context("capture failed")?;
            for s in style::variants(&raw) {
                let img = compose::export(&raw, &s, compose::DEFAULT_PAD_FACTOR, None, 0);
                let p = outdir.join(format!("matte-{}.png", s.name.to_lowercase()));
                img.save(&p)?;
                eprintln!("{} {}x{}", p.display(), img.width(), img.height());
            }
            raw.save(outdir.join("raw.png"))?;
            Ok(())
        }
        // Record the primary monitor region for N seconds (testing).
        Some("--record-test") => {
            let secs: u64 = args.get(1).map(|s| s.parse().unwrap_or(4)).unwrap_or(4);
            let mon = unsafe {
                windows::Win32::Graphics::Gdi::MonitorFromPoint(
                    windows::Win32::Foundation::POINT { x: 0, y: 0 },
                    MONITOR_DEFAULTTOPRIMARY,
                )
            };
            let rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: 640,
                bottom: 480,
            };
            schedule_recording_stop(secs);
            record::session(record::Target::region(rect, mon), true)?;
            // Keep pumping briefly so the review window can be inspected.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut msg = MSG::default();
            unsafe {
                while std::time::Instant::now() < until {
                    while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
                        &mut msg,
                        None,
                        0,
                        0,
                        windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                    )
                    .as_bool()
                    {
                        let _ =
                            windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            Ok(())
        }
        // Hands-off window-recording probe. The recording path is real; only
        // the stop action is timed so resize and editor behavior can be tested
        // without synthesizing Matteshot's global shortcuts.
        Some("--record-window-test") => {
            let needle = args
                .get(1)
                .context("--record-window-test <title> [seconds]")?;
            let secs: u64 = args.get(2).and_then(|value| value.parse().ok()).unwrap_or(6);
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            schedule_recording_stop(secs);
            record::session(record::Target::window(hwnd), false)?;

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10 * 60);
            let mut msg = MSG::default();
            unsafe {
                while std::time::Instant::now() < deadline
                    && window::find_by_class("matteshot_recdone").is_some()
                {
                    while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
                        &mut msg,
                        None,
                        0,
                        0,
                        windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                    )
                    .as_bool()
                    {
                        let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
            Ok(())
        }
        // Scroll-capture a window by title, save raw (testing).
        Some("--scroll-test") => {
            let needle = args.get(1).context("--scroll-test <title>")?;
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            let img = scroll::capture(scroll::Target::centered_window(hwnd))?;
            let p = std::env::temp_dir().join("matteshot-scroll.png");
            img.save(&p)?;
            eprintln!("saved {}x{} -> {}", img.width(), img.height(), p.display());
            Ok(())
        }
        // Video export probe: cut [start,end] seconds and optionally apply
        // one of the 1-based matte choices.
        Some("--trim-test") => {
            let src = std::path::PathBuf::from(
                args.get(1).context("--trim-test <file> <a> <b> [1-7]")?,
            );
            let a: f64 = args.get(2).map(|s| s.parse().unwrap_or(1.0)).unwrap_or(1.0);
            let b: f64 = args.get(3).map(|s| s.parse().unwrap_or(3.0)).unwrap_or(3.0);
            let probe = trim::probe(&src, 6, 54)?;
            eprintln!(
                "probe: {:.2}s, {} thumbs",
                probe.duration_100ns as f64 / 1e7,
                probe.thumbs.len()
            );
            let selected = if let Some(value) = args.get(4) {
                let index = value
                    .parse::<usize>()
                    .ok()
                    .filter(|index| (1..=7).contains(index))
                    .context("matte must be 1-7")?
                    - 1;
                let (bytes, w, h) = probe.thumbs.first().context("video has no preview frame")?;
                let frame = trim::bgra_to_rgba(bytes, *w, *h);
                crate::style::variants(&frame).get(index).cloned()
            } else {
                None
            };
            let dst = src.with_extension(if selected.is_some() { "matte.mp4" } else { "trim.mp4" });
            trim::cut_with_matte(
                &src,
                &dst,
                (a * 1e7) as i64,
                (b * 1e7) as i64,
                selected.as_ref(),
            )?;
            eprintln!("exported -> {}", dst.display());
            Ok(())
        }
        // Full video editor export probe. Uses a deterministic matte and one
        // sample of every annotation type without touching the clipboard.
        Some("--video-edit-test") => {
            let src =
                std::path::PathBuf::from(args.get(1).context("--video-edit-test <mp4>")?);
            let probe = trim::probe(&src, 8, 72)?;
            let duration = probe.duration_100ns.max(5_000_000);
            let (bytes, w, h) = probe.thumbs.first().context("video has no preview frame")?;
            let frame = trim::bgra_to_rgba(bytes, *w, *h);
            let style = crate::style::variants(&frame)
                .into_iter()
                .next()
                .context("no matte styles")?;
            let items = vec![
                video_edit::Item {
                    shape: video_edit::Shape::Text {
                        pos: (0.08, 0.08),
                        text: "Matteshot video edit".into(),
                    },
                    start: 0,
                    end: duration,
                    color: 3,
                    size: 1.35,
                    caption_style: video_edit::CaptionStyle::Box,
                    caption_box_opacity: 0.68,
                },
                video_edit::Item {
                    shape: video_edit::Shape::Arrow {
                        from: (0.14, 0.72),
                        to: (0.38, 0.50),
                    },
                    start: 0,
                    end: duration,
                    color: 0,
                    size: 1.0,
                    caption_style: video_edit::CaptionStyle::Shadow,
                    caption_box_opacity: 0.68,
                },
                video_edit::Item {
                    shape: video_edit::Shape::Rect {
                        a: (0.54, 0.22),
                        b: (0.82, 0.52),
                    },
                    start: 0,
                    end: duration,
                    color: 2,
                    size: 1.0,
                    caption_style: video_edit::CaptionStyle::Shadow,
                    caption_box_opacity: 0.68,
                },
                video_edit::Item {
                    shape: video_edit::Shape::Blur {
                        a: (0.58, 0.68),
                        b: (0.84, 0.82),
                    },
                    start: 0,
                    end: duration,
                    color: 0,
                    size: 1.0,
                    caption_style: video_edit::CaptionStyle::Shadow,
                    caption_box_opacity: 0.68,
                },
            ];
            let dst = src.with_extension("edit.mp4");
            let opts = compose::ComposeOpts {
                metric_scale: 1.0,
                pad_factor: 0.14,
                aspect: Some(1.0),
            };
            trim::cut_with_edit_progress(
                &src,
                &dst,
                0,
                duration,
                Some((&style, &opts)),
                &items,
                |_| {},
            )?;
            eprintln!("video editor export (1:1, 14% padding) -> {}", dst.display());
            Ok(())
        }
        Some("--duration-test") => {
            let src =
                std::path::PathBuf::from(args.get(1).context("--duration-test <mp4>")?);
            let source = trim::probe_opening(&src, 320, 180)?;
            eprintln!("{}", duration_test_report(source.duration_100ns));
            Ok(())
        }
        // Speed-section export probe. Compresses the middle half to 4x and
        // verifies the produced file reports the correspondingly shorter
        // playable duration.
        Some("--video-speed-test") => {
            let src =
                std::path::PathBuf::from(args.get(1).context("--video-speed-test <mp4>")?);
            let source = trim::probe_opening(&src, 320, 180)?;
            let duration = source.duration_100ns;
            anyhow::ensure!(
                meets_speed_export_min_duration(duration),
                "video must be at least one second"
            );
            let speed = video_speed::SpeedRange::new(duration / 4, duration * 3 / 4, 4);
            let map = video_speed::TimeMap::new(0, duration, &[speed])
                .map_err(anyhow::Error::msg)?;
            let expected = map.output_duration();
            let dst = src.with_extension("speed.mp4");
            let cancel = std::sync::atomic::AtomicBool::new(false);
            trim::cut_with_speed_edit_progress_cancel(
                &src,
                &dst,
                0,
                duration,
                None,
                &[],
                &[speed],
                video_edit::Crop::FULL,
                &cancel,
                |_| {},
            )?;
            trim::validate_video(&dst)?;
            let actual = trim::probe_opening(&dst, 320, 180)?.duration_100ns;
            const DURATION_TOLERANCE: i64 = 1_000_000; // 100ms in 100ns ticks.
            anyhow::ensure!(
                (actual - expected).abs() <= DURATION_TOLERANCE,
                "speed export duration was {:.2}s; expected {:.2}s",
                actual as f64 / 1e7,
                expected as f64 / 1e7
            );
            eprintln!(
                "video speed export: {:.2}s -> {:.2}s -> {}",
                duration as f64 / 1e7,
                actual as f64 / 1e7,
                dst.display()
            );
            Ok(())
        }
        // Paced editor-playback probe. Decodes three seconds at preview size,
        // never opens a window, writes a file, or touches the clipboard.
        Some("--playback-test") => {
            let src =
                std::path::PathBuf::from(args.get(1).context("--playback-test <mp4>")?);
            let paused = trim::preview_frame(&src, 0, 960, 540)?;
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let started = std::time::Instant::now();
            let mut frames = 0u32;
            let mut last = 0i64;
            let mut playback_size = None;
            trim::playback_frames(
                &src,
                0,
                30_000_000,
                960,
                540,
                &cancel,
                |frame| {
                    frames += 1;
                    last = frame.timestamp;
                    playback_size.get_or_insert((frame.width, frame.height));
                    true
                },
            )?;
            eprintln!(
                "paused: {}x{} · playback: {}x{} · {frames} frames through {:.2}s in {:.2}s",
                paused.1,
                paused.2,
                playback_size.unwrap_or_default().0,
                playback_size.unwrap_or_default().1,
                last as f64 / 10_000_000.0,
                started.elapsed().as_secs_f64()
            );
            Ok(())
        }
        // Open the focused recording editor around an existing MP4. This is
        // visual-only: it does not capture or touch the clipboard.
        Some("--review-test") => {
            let src =
                std::path::PathBuf::from(args.get(1).context("--review-test <mp4>")?);
            let probe = trim::probe(&src, 8, 72)?;
            let duration = probe.duration_100ns.max(0);
            recdone::show(
                src,
                None,
                ((duration as f64 / 10_000_000.0) * 30.0).round() as u32,
                (duration as u64 / 10_000_000).max(1),
                None,
            )?;
            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
        // OCR probe: recognize and print (no clipboard) — testing.
        Some("--ocr") => {
            let needle = args.get(1).context("--ocr needs a title substring")?;
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            let img = capture::capture_window(hwnd)?;
            let text = ocr::recognize(&img)?;
            eprintln!("--- {} chars ---", text.len());
            for line in text.lines().take(12) {
                eprintln!("{line}");
            }
            Ok(())
        }
        // Word-box probe for select-text mode: prints each recognized word in
        // capture coordinates so the overlay geometry can be checked headlessly.
        // With a destination path, writes the word boxes as JSON instead of
        // printing them. matteshot.app's demo editor ships that file so its
        // select-text is this engine's real output over the sample capture
        // rather than a mock.
        Some("--ocr-words") => {
            if args.len() > 3 {
                bail!("--ocr-words <title|png> [out.json]");
            }
            let target = args
                .get(1)
                .context("--ocr-words <title|png> [out.json]")?;
            // A path exercises oversized captures (scroll stitches) that no
            // live window can reach.
            let img = if std::path::Path::new(target).is_file() {
                image::open(target).context("open image")?.to_rgba8()
            } else {
                let hwnd = window::find_by_title(target)
                    .with_context(|| format!("no visible window matching {target:?}"))?;
                capture::capture_window(hwnd)?
            };
            let words = ocr::recognize_words(&img)?;
            if let Some(out) = args.get(2) {
                let round = |value: f32| (value * 10.0).round() / 10.0;
                let payload = serde_json::json!({
                    "width": img.width(),
                    "height": img.height(),
                    "words": words
                        .iter()
                        .map(|word| {
                            let (x0, y0, x1, y1) = word.rect;
                            serde_json::json!({
                                "text": word.text,
                                "line": word.line,
                                "rect": [round(x0), round(y0), round(x1), round(y1)],
                            })
                        })
                        .collect::<Vec<_>>(),
                });
                // Compact: a generated asset a browser downloads, not
                // something anyone hand-edits.
                std::fs::write(out, serde_json::to_string(&payload)?)
                    .with_context(|| format!("write {out}"))?;
                eprintln!(
                    "{} words over {}x{} -> {out}",
                    words.len(),
                    img.width(),
                    img.height()
                );
                return Ok(());
            }
            eprintln!(
                "--- {} words over {}x{} ---",
                words.len(),
                img.width(),
                img.height()
            );
            for word in words.iter() {
                let (x0, y0, x1, y1) = word.rect;
                eprintln!(
                    "line {:>2}  [{:>6.1},{:>6.1} {:>6.1}x{:>5.1}]  {}",
                    word.line,
                    x0,
                    y0,
                    x1 - x0,
                    y1 - y0,
                    word.text
                );
            }
            Ok(())
        }
        // Render sample annotations onto a capture and save raw (testing).
        Some("--annotate-demo") => {
            let needle = args.get(1).context("--annotate-demo needs a title substring")?;
            let hwnd = window::find_by_title(needle)
                .with_context(|| format!("no visible window matching {needle:?}"))?;
            let mut img = capture::capture_window(hwnd)?;
            let (w, h) = (img.width() as f32, img.height() as f32);
            let anns = vec![
                annotate::Annotation {
                    shape: annotate::Shape::Arrow {
                        from: (w * 0.15, h * 0.75),
                        to: (w * 0.45, h * 0.4),
                    },
                    color: 0,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Rect {
                        a: (w * 0.55, h * 0.3),
                        b: (w * 0.9, h * 0.5),
                    },
                    color: 2,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Blur {
                        a: (w * 0.55, h * 0.6),
                        b: (w * 0.9, h * 0.75),
                        solid: false,
                    },
                    color: 0,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Text {
                        pos: (w * 0.12, h * 0.82),
                        text: "the bug is here".into(),
                    },
                    color: 1,
                    size: 1.0,
                    text_style: annotate::TextStyle::Box,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Line {
                        from: (w * 0.1, h * 0.12),
                        to: (w * 0.45, h * 0.12),
                    },
                    color: 3,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Ellipse {
                        a: (w * 0.52, h * 0.08),
                        b: (w * 0.95, h * 0.24),
                    },
                    color: 1,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Highlight {
                        a: (w * 0.08, h * 0.28),
                        b: (w * 0.45, h * 0.36),
                    },
                    color: 1,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Counter { pos: (w * 0.2, h * 0.55), n: 1 },
                    color: 0,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
                annotate::Annotation {
                    shape: annotate::Shape::Counter { pos: (w * 0.5, h * 0.62), n: 2 },
                    color: 0,
                    size: 1.0,
                    text_style: annotate::TextStyle::Shadow,
                    text_box_opacity: 0.68,
                },
            ];
            annotate::render(&mut img, &anns, 1.0, (0.0, 0.0), None);
            let p = std::env::temp_dir().join("matteshot-annotate-demo.png");
            img.save(&p)?;
            eprintln!("saved {}", p.display());
            Ok(())
        }
        // Open only the settings window (testing).
        Some("--settings") => {
            settings::open()?;
            let mut msg = MSG::default();
            unsafe {
                while settings::is_open() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
        // Open only the history window (testing).
        Some("--history") => {
            history::open()?;
            let mut msg = MSG::default();
            unsafe {
                while history::is_open() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
        // Open the first-run surface without changing the user's real config.
        Some("--welcome") => {
            welcome::open_preview()?;
            let mut msg = MSG::default();
            unsafe {
                while welcome::is_open() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
        // Download and fully verify the published installer without running
        // it. Proves the signed-release and Authenticode gates before anything
        // is trusted enough to execute.
        // Authenticode gate probe: must accept our installer and reject
        // everything else, including files Windows itself trusts.
        Some("--verify-signature-test") => {
            let path = args
                .get(1)
                .context("--verify-signature-test needs a file path")?;
            match installer::verify_signature(std::path::Path::new(path)) {
                Ok(()) => eprintln!("ACCEPT {path}"),
                Err(error) => eprintln!("REJECT {path}: {error:#}"),
            }
            Ok(())
        }
        Some("--update-stage-test") => {
            // An explicit URL lets this exercise the gates even when the app is
            // already current.
            let (url, version) = match args.get(1) {
                Some(url) => (url.clone(), "probe".to_string()),
                None => match update::check_once()? {
                    Some(update) => (update.download_url, update.version),
                    None => {
                        eprintln!("already current at {}", env!("CARGO_PKG_VERSION"));
                        return Ok(());
                    }
                },
            };
            eprintln!("staging {version} from {url}");
            let staged = installer::stage(&url, &version, |percent| {
                if percent % 25 == 0 {
                    eprintln!("  {percent}%");
                }
            })?;
            let bytes = std::fs::metadata(&staged).map(|m| m.len()).unwrap_or(0);
            // run-probes.ps1 matches this line, so keep the wording stable.
            eprintln!(
                "verified signed release + Authenticode: {} ({bytes} bytes)",
                staged.display()
            );
            eprintln!("not installing (probe only)");
            Ok(())
        }
        // The whole production path end to end, minus the wait for an idle
        // moment: check, download, verify, install silently (testing).
        Some("--update-install-now") => {
            // An explicit URL skips the version comparison so a build can
            // install the published artifact regardless of its own version.
            let (url, version) = match args.get(1) {
                Some(url) => (url.clone(), "probe".to_string()),
                None => {
                    let update =
                        update::check_once()?.context("no newer version published")?;
                    (update.download_url, update.version)
                }
            };
            eprintln!("staging {version} from {url}");
            let staged = installer::stage(&url, &version, |_| {})?;
            eprintln!("verified: {}", staged.display());
            installer::launch(&staged)?;
            eprintln!("installer started silently");
            Ok(())
        }
        // Live update endpoint probe (testing; never downloads anything).
        Some("--update-test") => {
            match update::check_once()? {
                Some(update) => eprintln!(
                    "update available: {} -> {}",
                    update.version, update.download_url
                ),
                None => eprintln!("update check: current ({})", env!("CARGO_PKG_VERSION")),
            }
            Ok(())
        }
        // Countdown only, with no capture after it: proves the pill paints,
        // counts, and can be cancelled without writing anything.
        Some("--delay-test") => {
            let seconds = args
                .get(1)
                .and_then(|v| v.parse().ok())
                .unwrap_or(delay::DEFAULT_SECONDS);
            let started = std::time::Instant::now();
            let completed = delay::countdown(seconds)?;
            eprintln!(
                "delay: requested={seconds}s effective={}s elapsed={:.1}s {}",
                delay::sanitize(seconds),
                started.elapsed().as_secs_f32(),
                if completed { "completed" } else { "cancelled" }
            );
            Ok(())
        }
        Some(other) => bail!(
            "unknown argument {other:?}; usage: matteshot [--once [--window <title-substring>] [--pick <1-7>] [--overlay] | --bench <title> | --overlay-bench [batched|sequential] | --record-window-test <title> [seconds] | --review-test <mp4> | --video-edit-test <mp4> | --video-speed-test <mp4> | --duration-test <mp4> | --welcome | --delay-test [seconds] | --take-printscreen | --restore-printscreen | --quit]"
        ),
        None => unreachable!("main runs the app when there are no arguments"),
    }
}

/// Time the editor's two preview-rebuild paths across working-bitmap sizes.
///
/// The editor rebuilds in two shapes and they cost very differently, so a
/// single number would be misleading. A *cold* rebuild recomposes the matte
/// and is what a matte, padding, or aspect change pays. A *cached* rebuild
/// reuses that composite and only restamps annotations, which is what every
/// annotation edit pays — the interactive one, and the one that decides
/// whether a larger preview feels slower to draw on.
fn preview_bench(long_edge: u32) -> Result<()> {
    use rayon::prelude::*;

    let height = (long_edge as f32 * 1694.0 / 2862.0) as u32;
    // Fine detail, so a resize has real work to do rather than smearing flat
    // colour. Timing barely cares; realism costs nothing here.
    let mut raw = RgbaImage::new(long_edge, height);
    for (x, y, pixel) in raw.enumerate_pixels_mut() {
        let checker = ((x / 3 + y / 3) % 2) as u8;
        *pixel = image::Rgba([
            32u8.saturating_add(checker * 180),
            40u8.saturating_add((y % 251) as u8),
            60u8.saturating_add((x % 199) as u8),
            255,
        ]);
    }
    let style = style::variants(&raw)
        .into_iter()
        .next()
        .context("no matte styles")?;

    // A working set on the heavy side of typical: shapes cost per pixel they
    // cover, so under-annotating would flatter the larger sizes.
    let annotations: Vec<annotate::Annotation> = vec![
        annotate::Shape::Rect {
            a: (120.0, 140.0),
            b: (900.0, 700.0),
        },
        annotate::Shape::Arrow {
            from: (200.0, 900.0),
            to: (1200.0, 1300.0),
        },
        annotate::Shape::Ellipse {
            a: (1300.0, 200.0),
            b: (2000.0, 800.0),
        },
        annotate::Shape::Highlight {
            a: (300.0, 1400.0),
            b: (1800.0, 1500.0),
        },
        annotate::Shape::Text {
            pos: (400.0, 300.0),
            text: "Annotation".into(),
        },
        annotate::Shape::Counter {
            pos: (1000.0, 1000.0),
            n: 3,
        },
    ]
    .into_iter()
    .map(|shape| annotate::Annotation {
        shape,
        color: 0,
        size: 1.0,
        text_style: annotate::TextStyle::Shadow,
        text_box_opacity: 1.0,
    })
    .collect();

    let time = |runs: u32, body: &mut dyn FnMut()| -> f64 {
        // One untimed pass first: the allocator and any lazy init should not
        // land on the first measured run.
        body();
        let start = std::time::Instant::now();
        for _ in 0..runs {
            body();
        }
        start.elapsed().as_secs_f64() * 1000.0 / runs as f64
    };

    // Order-of-magnitude guards, deliberately not performance targets. The
    // real interactive claim is that an annotation edit lands inside a frame,
    // which is ~5ms on a developer machine, but this runs on CI hardware too
    // and a bound tight enough to be a target would fail there for no reason.
    // These survive a runner several times slower while still catching an edit
    // that got an order of magnitude more expensive — which is what a
    // regression here would look like.
    const CACHED_BUDGET_MS: f64 = 40.0;
    const COLD_BUDGET_MS: f64 = 200.0;

    eprintln!(
        "preview bench: source {long_edge}x{height}, {} annotations",
        annotations.len()
    );
    eprintln!(
        "{:>6}  {:>11}  {:>7}  {:>7}  {:>7}",
        "cap", "preview", "source", "cold", "cached"
    );

    let mut over_budget: Vec<String> = Vec::new();
    let (mut worst_cold, mut worst_cached) = (0.0f64, 0.0f64);

    for cap in [1200u32, 1600, 2000, 2400, 2862, long_edge] {
        if cap > long_edge {
            continue;
        }
        let metric = (cap as f32 / long_edge as f32).min(1.0);
        let small = if metric < 1.0 {
            image::imageops::resize(
                &raw,
                (long_edge as f32 * metric) as u32,
                (height as f32 * metric) as u32,
                image::imageops::FilterType::Triangle,
            )
        } else {
            raw.clone()
        };
        let opts = compose::ComposeOpts {
            metric_scale: metric,
            pad_factor: compose::DEFAULT_PAD_FACTOR,
            aspect: None,
        };
        let (sw, sh) = (small.width() as usize, small.height() as usize);
        let layout = compose::layout(sw, sh, &opts);
        let offset = (layout.pad_x as f32, layout.pad_y as f32);

        // Source build: downscaling the capture and its drag-quality half.
        // Paid once when the pane grows, not per rebuild.
        let source = time(3, &mut || {
            let built = tweak::preview_sources_for_bench(&raw, cap);
            std::hint::black_box(&built);
        });

        // Cold: recompose the matte, blend the content in, stamp annotations,
        // swizzle to BGRA. What a matte/padding/aspect change pays.
        let cold = time(3, &mut || {
            let mut base = compose::compose_base(sw, sh, &style, &opts);
            compose::blend_content(&mut base, &small, &opts);
            annotate::render(&mut base, &annotations, metric, offset, None);
            let mut bgra = base.into_raw();
            bgra.par_chunks_mut(4).for_each(|pixel| {
                pixel.swap(0, 2);
                pixel[3] = 255;
            });
            std::hint::black_box(&bgra);
        });

        // Cached: the composite is reused, so this is the clone, the
        // annotation stamp, and the swizzle. What every annotation edit pays.
        let mut base = compose::compose_base(sw, sh, &style, &opts);
        compose::blend_content(&mut base, &small, &opts);
        let cached = time(5, &mut || {
            let mut img = base.clone();
            annotate::render(&mut img, &annotations, metric, offset, None);
            let mut bgra = img.into_raw();
            bgra.par_chunks_mut(4).for_each(|pixel| {
                pixel.swap(0, 2);
                pixel[3] = 255;
            });
            std::hint::black_box(&bgra);
        });

        eprintln!(
            "{:>6}  {:>11}  {:>5.1}ms  {:>5.1}ms  {:>5.1}ms",
            cap,
            format!("{}x{}", small.width(), small.height()),
            source,
            cold,
            cached
        );

        worst_cold = worst_cold.max(cold);
        worst_cached = worst_cached.max(cached);
        if cached > CACHED_BUDGET_MS {
            over_budget.push(format!(
                "an annotation edit at {cap} takes {cached:.1}ms, over {CACHED_BUDGET_MS:.0}ms"
            ));
        }
        if cold > COLD_BUDGET_MS {
            over_budget.push(format!(
                "a matte change at {cap} takes {cold:.1}ms, over {COLD_BUDGET_MS:.0}ms"
            ));
        }
    }

    if !over_budget.is_empty() {
        for line in &over_budget {
            eprintln!("over budget: {line}");
        }
        bail!("preview rebuild is over budget");
    }
    // run-probes.ps1 matches this line, so keep the wording stable.
    eprintln!(
        "preview rebuild within budget: worst cold {worst_cold:.1}ms of {COLD_BUDGET_MS:.0}ms, \
         worst cached {worst_cached:.1}ms of {CACHED_BUDGET_MS:.0}ms"
    );
    Ok(())
}

/// Auto-stop for the headless recording probes: close this session's stop
/// pill `secs` after the capture loop's encoding clock starts.
///
/// The countdown must not start at spawn, and the pill's appearance is not
/// enough either: recui creates it before WGC and the encoder finish setting
/// up on the worker. Counted from either of those, a 3-second probe on a
/// starved CI VM once shipped a 0.17s fixture and the strict probe suite
/// failed on it. `record::PROBE_CAPTURE_RUNNING` flips exactly when encoded
/// time starts accumulating, so the requested seconds measure recording.
///
/// The pill is looked up at fire time, restricted to this process: caching a
/// desktop-wide handle across the sleep could close the resident app's pill
/// (leaving this session recording until the job timeout) or post to a
/// recycled handle.
fn schedule_recording_stop(secs: u64) {
    std::thread::spawn(move || {
        use std::sync::atomic::Ordering;
        // Bounded wait: if capture never starts the session failed and its
        // own error already ended the probe; there is nothing to stop.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !record::PROBE_CAPTURE_RUNNING.load(Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_secs(secs));
        if let Some(pill) = crate::window::find_own_by_class("matteshot_recui") {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    Some(pill),
                    windows::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
    });
}

/// `--video-speed-test` compresses the middle half. A source under one
/// second is not a broken exporter — it is a fixture the harness should
/// have replaced. 10_000_000 is one second in Media Foundation's 100ns units.
fn meets_speed_export_min_duration(duration_100ns: i64) -> bool {
    duration_100ns >= 10_000_000
}

/// Integer 100ns ticks so the probe harness cannot round 0.9995s into 1.00s
/// and then send a sub-second clip into `--video-speed-test`.
fn duration_test_report(duration_100ns: i64) -> String {
    format!("duration_100ns: {duration_100ns}")
}

#[cfg(test)]
mod speed_export_min_duration_tests {
    use super::{duration_test_report, meets_speed_export_min_duration};

    #[test]
    fn duration_test_prints_integer_ticks_not_rounded_seconds() {
        // `{:.2}s` would print 0.9995s as 1.00s; the harness used that to
        // decide speed-export was ready while Rust still required 10_000_000.
        assert_eq!(duration_test_report(9_995_000), "duration_100ns: 9995000");
        assert!(!meets_speed_export_min_duration(9_995_000));
    }

    #[test]
    fn ci_short_fixture_is_below_the_floor() {
        assert!(!meets_speed_export_min_duration(6_000_000));
    }

    #[test]
    fn exactly_one_second_meets_the_floor() {
        assert!(meets_speed_export_min_duration(10_000_000));
    }

    #[test]
    fn just_under_one_second_is_below_the_floor() {
        assert!(!meets_speed_export_min_duration(9_999_999));
    }

    #[test]
    fn good_ci_clip_meets_the_floor() {
        assert!(meets_speed_export_min_duration(29_000_000));
    }

    #[test]
    fn zero_and_negative_are_below_the_floor() {
        assert!(!meets_speed_export_min_duration(0));
        assert!(!meets_speed_export_min_duration(-1));
    }
}
