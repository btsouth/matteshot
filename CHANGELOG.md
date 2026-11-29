# Changelog

Notable changes to Matteshot. Releases before 0.21.0 are listed on [GitHub Releases](https://github.com/btsouth/matteshot/releases).

## 0.22.0 (2026-11-29)

### New

- Redaction has two styles. Mosaic now uses blocks big enough that the text underneath cannot be read back, and Solid paints an opaque box. Pick one with the Mosaic and Solid buttons while Blur is selected, or switch an existing redaction.
- Redo in both editors with Ctrl+Y or Ctrl+Shift+Z.
- Zoom in the screenshot editor: Ctrl+mouse wheel, Ctrl+Plus and Ctrl+Minus, up to 800%. Ctrl+0 fits the picture again. Scroll, middle-drag or hold Space and drag to move around.
- Settings has a capture shortcut that opens the capture overlay, like PrtScn. The old shortcut row is now called Window shortcut.
- While dragging out a region, a magnifier shows the pixels under the corner, and holding Space moves the whole selection.
- In the picker, Del throws the capture away: the saved file, its History entry and the copy on the clipboard. Up and Down also move between styles.
- Pressing T in the picker takes the unedited copy back off the clipboard, unless you have copied something else since.
- Padding and aspect chosen in the editor are remembered for the next capture.

### Changed

- The capture overlay no longer has Window and Region buttons. Hovering already picks a window and dragging already picks a region.
- The Render quality setting is gone. Exports are never upscaled.
- The custom output size in Settings is typed straight into the Custom button.

### Fixed

- Alt+PrtScn, Win+PrtScn and other PrtScn combinations go to Windows again. Only PrtScn and Shift+PrtScn open Matteshot.
- A key held down while the capture overlay opened (Shift, Ctrl, Alt or Win) no longer stays stuck after it closes.
- Delayed capture now captures the menu you opened during the countdown.
- The capture toolbar, picker, countdown and recording controls are the right size on 150% and 200% displays.
- Very tall scrolling captures no longer use several GB of memory to save.
- The editor preview cuts off captions and arrows at the picture edge the same way the saved image does.
- Text captions keep their own color, so the next arrow or box is not turned white.
- Ctrl+S saves. Ctrl+A, Ctrl+R, Ctrl+T, Ctrl+B and Ctrl+P no longer pick a drawing tool.
- Closing a tab or the editor with unsaved annotations or a crop now asks first.
- A recording that hits a capture error partway through keeps what was recorded instead of deleting it.
- Diagnostics no longer include file paths.
- The picker no longer cuts off its hint line on short, wide captures.
- Pressing one of Matteshot's own shortcuts while setting a new one in Settings no longer starts a capture.
- The notes next to the shortcut buttons in Settings fit in the window.
- Updated a cryptography library used to check update signatures (RUSTSEC-2026-0620).

### For people who host their own share server

- Videos can be seeked in Safari, downloads have proper file names, and shared links show a preview in chat apps.

## 0.21.1 (2026-09-27)

- Settings saved as UTF-8 with a byte-order mark, including files written by Windows PowerShell 5.1, now load correctly. Previously, Matteshot fell back to defaults, turning off PrtScn capture and clearing the capture shortcut in the app.

## 0.21.0 (2026-09-26)

### Free and open source

- Matteshot is now free and open source under MIT OR Apache-2.0. The source is on GitHub.
- The 14-day trial, license keys, activation, device limits and the update term are gone. Nothing in the app checks a license, contacts a license server, or stops working offline.
- An install that had an ended trial or a paid license keeps working without doing anything. The old `license.json` and registry values are left where they were and ignored; settings, History and captures are untouched.
- Usage statistics are gone. Matteshot sends no telemetry of any kind, and the consent box on the welcome screen and the checkbox in Settings are removed. A config that still has the old `telemetry` keys loads normally.
- Share is no longer part of the official build, because there is no longer a hosted upload service. It is available to anyone who builds with `--features share` and runs their own server from `share-server/`; see `docs/self-hosting-share.md`.
- The tray menu no longer has Buy or license entries, and Settings no longer has Deactivate or the update-term note. Its footer reads "Free and open source".
- Updates still arrive automatically and are still verified against the signed release record and the Authenticode signature before they install.

### Fixes and hardening since 0.20.0

- The picker no longer shows "copied" until the background copy has actually landed.
- A recording or an export is no longer deleted when its validation check cannot run or the final rename fails; the partial file is kept for recovery.
- A corrupt config file stays in place until a good copy has been written.
- History opens straight away and decodes thumbnails in the background at a bounded size.
- History keeps rows for captures on an ejected drive or offline share instead of dropping them, and Delete on such a row fails without touching the index. The message now says the drive or folder is unavailable instead of guessing that a volume went offline.
- History drops rows for captures deleted in Explorer and writes the pruned list back. Settings has a new **Clear History titles** action.
- Settings fits inside the monitor's work area and scrolls, so its bottom controls stay reachable on small or scaled screens.
- Screenshot export composes at the output size before padding to an aspect ratio, so tall scroll captures no longer build huge canvases.
- Quitting or uninstalling puts the PrtScn key back the way it was before Matteshot took it, instead of always turning Snipping Tool on.
- Updates are only authorized by an Ed25519-signed release record, and the staged installer's hash and signature are checked again right before it runs. A failed or deferred automatic install is retried on the next check.
- The executable and installer carry complete publisher and version metadata.
- A second Share click while an upload is running is refused.
- Recording warns when part of the picture came out black because it was protected video.

### For contributors

- New: `LICENSE-MIT`, `LICENSE-APACHE`, `SECURITY.md`, `CONTRIBUTING.md`, issue and pull request templates, `docs/ARCHITECTURE.md`, `docs/RELEASING.md`, and `docs/self-hosting-share.md`.
- CI runs for pull requests from forks on GitHub-hosted runners with no secrets. It checks formatting, tests and lints both the default and the `share` build, enforces a dependency license and source policy with cargo-deny, and tests the share server.
- The version resource is generated with `embed-resource` in place of the unmaintained `winres`, which also lets the Windows target be type-checked and linted from Linux with `cargo xwin`.
- GitHub Actions and the share server's dependencies are updated, and Dependabot now watches Cargo, npm and Actions.
- Rust dependencies are current: `windows` 0.62, `winreg` 0.56, `dirs` 7, `sha2` 0.11, `ed25519-dalek` 3 and `base64` 0.23, plus every compatible update. Config, History and log locations are unchanged.
