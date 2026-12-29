# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **`quick-write`** (sway; Hyprland 0.56 from 0.56.2 with `hyprland.conf` or a
  Lua configuration, 0.57 from 0.57.2): the desktop side of Claude Desktop's
  Quick write on Wayland - hold keys, focused-field probe, clipboard over
  data-control, paste and placement of the card, as JSON lines. `doctor` reports
  it as `quickWrite`.
- **`quick-write` on three more compositors**, each with what it offers for key
  bindings (README has the table, `ready.caps.notes` the limits):
  Umbriel (1.1.0) over its IPC; Wayfire (0.10 and newer) with its plugins `ipc`,
  `ipc-rules`, `command` and `wm-actions`; niri newer than 26.04 (at the time of
  writing its development branch) through one file that the user includes in the
  niri configuration, with `quick-write-signal` as the internal command its
  bindings start. What the user has to do first is a setup step
  (`wayfire-plugins`, `niri-include`), now also in the `unavailable` line and in
  `doctor` when Quick write is not available. A socket that belongs to the
  current `WAYLAND_DISPLAY` decides which compositor it is when several are named
  in the environment. `doctor.compositor` also says `umbriel` and `wayfire`.
- **`quick-write`: other hold keys.** `set-keys` also takes the left modifiers,
  pairs of left and right ones, F1 to F24, Pause, Scroll Lock, Insert and Menu.
  `caps.holdKeys` says which of them a desktop can serve and whether applications
  still get them; the answer of `set-keys` has a `detail` per role (code and owner of
  a refused key, cost of a bound one). `pause-keys` lets go of all keys while the app
  records a new one. Function keys need Wayfire 0.11: 0.10 crashes when the process
  that waits for the release of a key ends before it.
- **`quick-write` on niri: F8, F9 and F7 as default hold keys**
  (`caps.holdKeys.defaults`; thanks @kevclark, #5). A hold of a key that is no
  modifier no longer binds all other keys, so other apps keep their own shortcuts
  with Ctrl, Shift or Alt. Other keys then do not cancel the dictation, except
  Escape and the other hold keys. niri still reads its configuration again at each
  dictation, because the app takes Escape while it listens.
- **`ax-focused`** (`cu-atspi` `focused.v1`): the element with keyboard focus.

### Fixed

- **`quick-write` only copied the text after another program had turned the
  desktop's accessibility switch off.** With `--ax-lease` every hold looks at the
  switch and turns it on again, and a probe that found nothing is repeated once
  after that.
- **`quick-write` no longer pastes into a password field** that got the focus after
  the app had looked: the field is read once more right before the keys
  (`{"pasted":false,"reason":"a password field has the keyboard"}`).
- **`quick-write` missed a screen lock while a dictation was being cleaned up or a
  card was shown** (sway, Umbriel, Wayfire, niri): those desktops do not tell, and it
  only looked during a hold.
- `quick-write` on Wayfire: a letter typed within 150 ms after the hold key (Right
  Ctrl + C) now keeps the hold from starting when the key stays down.
- **Hyprland: a request of exactly 1023 bytes, or a multiple, no longer stops the
  desktop for 1.5 s** (`abort-watch` and everything else that talks to
  Hyprland). Hyprland waited for the rest of the request.
- **sway: a profile no longer loses its Quick write keys when it cleans up after
  another one** that was killed together with its guard process.
- `quick-write` binds its keys again when the user gives a hold key back in the
  configuration, and now also starts a hold with it; a `caps` line with `keys` tells.
- `quick-write` tries again by itself when another profile was busy with the keys.
- `quick-write` counts hyprlock as a screen locker on sway too.
- `quick-write` on sway took a screen locker that had ended, but that its parent
  never waited for, for a locked screen.
- **Screenshots and zoom failed where the compositor offers a 24-bit screencopy
  format**, as wlroots does with the GLES2 renderer on NVIDIA's driver
  (`unsupported screencopy pixel format Bgr888`): the 24-bit `BGR888` and
  `RGB888` shm formats are read, for outputs and for single windows.
- `doctor.abortWatch.consumes` was `true` on every sway. With sway's default
  keyboard grouping apps do get the Escape; it is `true` only with
  `keyboard_grouping none`.

### Changed

- **The overlay's edge indicator is Claude Desktop 19.9903.0's** (`cu-overlay`
  dce9e85): one static 4 px rim in rgb(198,97,63) for both `look` values, no
  blur bands and no pulse; `look: "rim"` still adds the arrow and press ring.
  `ready.alphaModifier` now covers fades and capture hides only, and
  `doctor`'s `overlay_alpha_modifier` says the same.
- **More secret labels withhold their value** (`cu-atspi` f5da3a9): the shared
  rule covers codes, keys, credentials and "password" in more languages, so
  more `ax-find` elements report `value_redacted: true`. The JSON schema is
  unchanged.
- **Accessibility commands use the shared `cu-atspi` flags** (36f727a):
  `ax-find` and `ax-action` gain the crate's features (window refs, deadline,
  root and skeleton walks, `--expect-json`, `ensure-*`, `scroll-to`,
  `set-value`), and `ax-features` prints the feature list without opening any
  connection. `doctor.atspi` carries `features`. With `--window-ref` used and
  `--expect-app-id` matching, a changed title is not `window_changed`; the app
  id check is never relaxed.
- **The overlay draws its text badge** (`cu-overlay` e1f1a91): `ready` reports
  `"badge": true` and `show` accepts `badgeText`. The binary embeds a Noto Sans
  subset (OFL 1.1, see THIRD-PARTY.md).
- **Masked screenshots capture each kept window on its own on Hyprland**
  (`ext_image_copy_capture_v1` with a foreign-toplevel source on 0.54+, else
  `hyprland_toplevel_export_v1` v2 on an upright output): the kept windows are
  drawn back to front at their IPC rects on #1E1E1E, with no layer,
  rounded-corner or occluder cut. A notification, bar or other window over a
  kept window is no longer in the image and no longer erases it (on Omarchy
  any notification made the whole image #1E1E1E). A covered kept window,
  including a tiled one under another window's fullscreen view, is shown
  whole. Kept windows on another workspace or output, hidden group members,
  unmapped or minimized ones are never captured. Menus and dropdowns of a kept
  X11 app are drawn when the app's process has no window that is not kept and
  they touch the kept window. A buffer that does not match its window's size
  (a window still animating) is captured again every 80 ms for up to 800 ms;
  only then does the call use the output cut. sway keeps the output cut. Fails closed
  as before, plus on a capture failure, a reused window address, a closed kept
  window, a 10-bit or out-of-range buffer, or no frame within 4 s.
- **Mask report.** `mask.capture` (`toplevel` | `output`); per kept window
  `shown`, `reason` (`other_workspace`, `minimized`, `other_output`, `covered`)
  and `coveredBy` (app ids, `layer:<namespace>`), in both modes; `appId` and
  `title` as the compositor reports them now, and `pid` from the same
  snapshot; toplevel mode adds `children` and `childrenSkipped`. Kept windows resolve by Hyprland window address where
  `hyprland_toplevel_mapping_v1` is advertised, so same-titled windows of one
  app can be kept apart.
- **`doctor`**: `screenshot_mask_mode`, `screenshot_mask_protocol`, toplevel
  gap `popups_outside_window`, and the four capture globals under `globals`.
- **Injected keys use their real key codes.** The virtual keyboard's keymap
  puts every key that has a US pc105 position there (Escape on KEY_ESC,
  Control on KEY_LEFTCTRL, letters, digits, named keys) and the rest on
  unmapped codes. Applications see the same keysyms as before; Hyprland,
  which matches its key bindings by key code, no longer sees an injected Ctrl
  as Escape.
- **Shift combos give the shifted symbol.** `key-sequence --keys shift+a`
  now delivers `A` (was `a`), `shift+1` delivers `!`, `ctrl+shift+a` delivers
  Control+`A`, `shift+tab` delivers `ISO_Left_Tab`, like a real keyboard.
  `type` still delivers every glyph exactly as given.

### Added

- **More key names.** `key-sequence` and `hold-key` accept the key names the
  Claude Desktop key parser accepts: `win` and `windows` (as `super`),
  `option` (as `alt`), `lctrl`, `lcontrol`, `rctrl`, `rcontrol` (as `ctrl`),
  `lshift`, `rshift` (as `shift`) and `del` (as `delete`). The left and right
  variants press the one left-hand modifier.
- **`overlay` (optional contract addition).** A long-running subcommand that
  draws Claude Desktop's Computer Use glow and drawn cursor on a click-through
  wlr-layer-shell surface (namespace `claude-cu-overlay`), through the shared
  cu-overlay crate (JSON-lines protocol 1, exit 0 on stdin EOF or parent
  death). `doctor` reports `capabilities: {overlay, overlay_alpha_modifier,
  overlay_fractional_scale}`. Per-window masked captures never contain it.
  The output cut on Hyprland leaves that surface out (no cut, not in
  `coveredBy`) only when its pid is the app or a direct child of it, so kept
  windows stay `shown` while the overlay is up.
- **`abort-watch` (optional contract addition).** Escape on a physical keyboard stops
  Computer Use: sway per-keyboard `bindsym --input-device` + `binding` event
  (consumes Escape while armed), Hyprland non-consuming per-device bind of the
  `event` dispatcher (Lua `hl.bind` over `eval`, hyprlang `bindnpkd`, global
  `bindnpd` fallback with counted suspend/resume). The bridge's own virtual
  keyboard never aborts; a user's own Escape binding makes it refuse to arm
  and is never unbound; binds are shared per compositor instance across
  profiles, cleared after a crash, healable with `abort-watch </dev/null`.
  `doctor` reports `abortWatch` with `stale`, `skippedKeyboards`, `consumes`.

- **Window geometry on sway and Hyprland.** `windows` fills `geometry`,
  `output`, `pid`, `is_visible` and `stacking_order` from the compositor IPC for
  every window whose app id + title is unique; ambiguous windows stay empty.
- **Mask mode.** `screenshot` / `zoom` take `--keep-window <id>` (repeatable)
  and `--mask-all`: everything but the visible parts of the kept windows is
  painted #1E1E1E, fail closed when a window cannot be located. Result key
  `mask`; `doctor` reports `window_geometry`, `screenshot_mask` and
  `screenshot_mask_gaps`.

- **CLI contract v1.** `doctor` always exits 0 and reports the contract keys
  (`contract`, `bridge`, `version`, `backend`, `session_match`,
  `backend_reachable`, `backend_error`, `session_supported`, ...) with the old
  keys as extras when a compositor answers; `session-end` reports
  `ended:false, daemon:"none"`; new `forget-session`; `tests/contract.rs`.

### Fixed

- **X keysym names for punctuation.** `key-sequence` and `hold-key` rejected
  the names xdotool takes (`ctrl+comma`, `ctrl+bracketleft`, `asciitilde`,
  `quotedbl`, ...) with "unsupported key name". Any name the built-in tables do
  not know is now looked up among the X keysym names, case-insensitively, with
  an exact-case match preferred (`Eacute` vs `eacute`).
- **Modifiers on wlroots compositors and on niri (measured on Sway; thanks @Konakonai, #3).** wlroots,
  and niri releases on smithay 0.7, do not derive modifier state from a virtual
  keyboard's key events (confirmed in their source), so on such sessions
  `key-sequence ctrl+c`, `hold-key` and
  `pointer-click --modifier` delivered the bare key or click. Each modifier
  press or release now also sends `modifiers()` with the depressed mask
  (Shift `0x1`, Control `0x4`, Mod1 `0x8`, Mod4 `0x40`); the mask is back at 0
  when the command ends. SIGTERM, SIGINT or SIGHUP during `hold-key` or a
  `pointer-click --modifier` burst releases the keys and the mask before the
  bridge exits (`128 + signal`), so a stopped command does not leave Ctrl
  held.
- **First input lost on a seat without input devices (thanks @Konakonai, #3).** Sway advertises a
  seat's pointer or keyboard capability only while a device provides it, so in
  a headless or nested session the bridge's fresh virtual device is what adds
  it, and clients had not bound `wl_pointer` / `wl_keyboard` yet when the
  events arrived: clicks did nothing and `type` dropped its first character.
  The bridge now reads the seat's capabilities before creating a device, does a
  roundtrip after creating it, and waits 50 ms only when the device added the
  capability. A seat that already has a keyboard or pointer, the usual desktop,
  pays no wait.
- **Screencopy wait is a 2 s wall-clock deadline, not 200 roundtrips.** Each
  roundtrip returns as soon as the compositor answers its sync request, before
  a frame is rendered, so the old wait ended too early for compositors that
  copy into the buffer on their next rendered frame (Hyprland at 4K, others
  under load) and failed with "screencopy did not complete (no ready event)". The bridge now polls the
  Wayland socket until `ready`, `failed` or 2 s; a compositor that answers at
  once still returns at once, only the upper bound grows. The timeout error
  reports the elapsed milliseconds.
- **Pointer on layouts that do not start at `(0,0)`.** Absolute motion now maps
  onto the layout's bounding box with its real origin (`x - min_x`,
  `y - min_y`, extents `max - min`, clamped to `extent - 1`), which is how
  wlroots' `wlr_cursor` interprets `motion_absolute`. Before, the extent was the
  right/bottom edge and negative coordinates clamped to 0, so a monitor left of
  or above the origin was unreachable and every point landed shifted by the
  negative offset.
- **Screenshots of rotated or flipped outputs.** Capture reads
  `wl_output.transform` and re-orients the screencopy buffer (after undoing
  y-invert) to the output's logical orientation for all eight transforms, so
  the image size and content match `screens`; `zoom` crops the right region.
  `screens` computes the fractional `scale` from the transform-swapped mode, so
  a rotated unscaled output reports 1.0 instead of e.g. 1.78.

## [0.1.0] - 2026-07-06

Initial experimental release. First-party wlroots-Wayland backend for Claude
Desktop's Computer Use, the sibling of `x11-bridge` and `kwin-portal-bridge`,
speaking the same one-shot CLI + JSON contract.

### Added

- **Output enumeration** (`screens`) via `wl_output` + `zxdg_output_manager_v1`:
  logical position/size, connector name, integer and fractional scale, refresh.
  The output at logical `(0,0)` is designated primary/active (Wayland has no
  primary concept).
- **Screenshot / zoom** (`screenshot`, `zoom`) via `zwlr_screencopy_manager_v1`
  (the `grim` protocol) into a `wl_shm` buffer. Handles xrgb/argb/xbgr/abgr8888
  and the y-invert flag. Downscale caps (long edge 1568, total 1.15 Mpx) and
  JPEG quality 75 match `x11-bridge` / `kwin-portal-bridge` exactly. `zoom`
  scales the logical crop region by the buffer/logical ratio for fractional
  displays.
- **Pointer input** (`pointer-move`/`-click`/`-scroll`/`-drag`) via
  `zwlr_virtual_pointer_manager_v1`. Absolute motion maps into the union of all
  outputs' logical extents (correct multi-monitor coordinates). Scroll is ~15
  units/notch, positive-down / positive-right (KDE / x11-bridge convention).
- **Held-button pair** (`left-mouse-down` / `left-mouse-up`) via a daemonized
  holder process: since a virtual pointer's held button releases on client
  disconnect, `left-mouse-down` forks a detached holder that keeps the
  connection (and the held button) alive until `left-mouse-up` signals it,
  coordinated by a profile-suffixed pidfile in `$XDG_RUNTIME_DIR`.
- **Keyboard input** (`key-sequence`, `type`, `hold-key`) via
  `zwp_virtual_keyboard_v1`. The required XKB keymap text is generated in-process
  (the wtype technique) so the binary never links libxkbcommon: sequential
  keycodes for four real modifier keys plus each requested keysym, with Unicode
  symbol names (`U597D`, `U1F600`) for CJK/emoji. The CU key-spec grammar parser
  and key-name tables are ported verbatim from `x11-bridge`.
- **Window queries** (`windows`, `frontmost-app`, `activate-window`) via
  `zwlr_foreign_toplevel_management_unstable_v1` - advertised by all three target
  compositors (Sway, Hyprland, and Niri; verified against niri's source), so
  `activate-window` works on all of them. `ext_foreign_toplevel_list_v1` is a
  list-only fallback for compositors that advertise only the ext protocol.
  Window info mirrors `x11-bridge`'s snake_case `WindowInfo`.
- **doctor** reports `WAYLAND_DISPLAY`, the detected compositor, and the bound
  version of every global the bridge depends on - the diagnostics backbone.
- **session-start / session-end** no-ops (`{"ok":true}`) for JS session parity.
- Pure-Rust, fully static musl builds for x86_64 and aarch64 (rust-lld,
  `+crt-static`); no libwayland, no libxkbcommon, no C dependencies.
- CI: fmt + clippy (`-D warnings`), build + test on both musl targets with a
  static-binary assertion, and a headless-sway end-to-end smoke test.

### Contract deviations from x11-bridge (documented in DESIGN.md)

- `WindowInfo.geometry` is always `{0,0,0,0}` - the foreign-toplevel protocols
  do not expose geometry.
- `app-under-point` returns `null` (no geometry to hit-test).
- `cursor-position` exits 1 - Wayland has no protocol to read the global pointer
  position without input focus (the JS executor uses Electron instead).
