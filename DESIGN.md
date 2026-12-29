# wlroots-bridge - design & contract (v0.1, experimental)

First-party wlroots-Wayland bridge for Claude Desktop's Computer Use on Linux.
It replaces the shell-out chain (`ydotool` for input, `grim` for screenshots,
`hyprctl` / `swaymsg`+`jq` / `niri msg` for window enumeration) on
**wlroots-based Wayland sessions** (Sway, Hyprland, Niri) with a single
pure-Rust, statically-linkable binary. It is the direct sibling of `x11-bridge`
(X11 / XWayland) and `kwin-portal-bridge` (KDE/Wayland) and speaks the **same
JSON contract**, so the JS executor treats them interchangeably.

- **Invoked by:** `js/cu_linux_executor.js` in `claude-desktop-extra`, via
  `execFileSync(bin, [subcommand, ...args])`, reading `JSON.parse(stdout.trim())`.
  The binary resolves from `$WLROOTS_BRIDGE_BIN` / `resourcesPath` / `$PATH`
  (wiring the resolver into the JS side is a separate workstream).
- **One-shot:** every subcommand is a short-lived process. No daemon, no
  persistent portal session (see [No-daemon rationale](#no-daemon-rationale)).
  The **one** exception is the `left-mouse-down` holder process (see
  [Held-button mechanism](#held-button-mechanism)).
- **Output:** exactly one JSON object/array on stdout. Errors: a human message
  on stderr and **exit code 1**. clap parse errors exit 2.

## Technology (pure Rust, Smithay ecosystem)

`wayland-client` (its `client_rust` backend - **no libwayland**),
`wayland-protocols` (`xdg_output`, `ext_foreign_toplevel_list`,
`ext_image_copy_capture`, `ext_image_capture_source`),
`wayland-protocols-wlr` (`virtual_pointer`, `screencopy`, `foreign_toplevel`),
`wayland-protocols-misc` (`virtual_keyboard`), and `wayland-scanner` for the
Hyprland protocols vendored in `protocols/` (`hyprland-toplevel-export-v1`,
`hyprland-toplevel-mapping-v1`, from hyprland-protocols 0.8.0, BSD-3-Clause). Plus `image` (JPEG), `xkeysym`,
`clap`, `serde`/`serde_json`, `base64`, `anyhow`. **No libxkbcommon** - the XKB
keymap the virtual keyboard needs is generated as text and compiled by the
compositor (see [Keymap generation](#keymap-generation)). The result is a fully
static musl binary that runs on every distro without runtime dependencies.

## Coordinate system

All coordinates are **Wayland global logical pixels** - the same space the JS
sends (`Math.round(x)`, `Math.round(y)`). A multi-monitor layout is one logical
plane; a monitor's `geometry.x/y` is its offset within it (from `xdg-output`
`logical_position`), which can be negative for an output left of or above
`(0,0)`. Absolute pointer motion maps a global logical coordinate into the
layout's bounding box (see [Pointer input](#pointer-input)). The `screencopy`
buffer is in an output's **physical** pixels and untransformed panel
orientation; capture undoes the frame's y-invert flag, then applies the
`wl_output.transform` (all eight: normal, 90, 180, 270, flipped, flipped-90/180/270,
following wlroots `wlr_box_transform`), so screenshots match the output's
logical orientation and the size `screens` reports. `zoom` then scales the
requested logical region by the image/logical ratio before cropping, so
fractional-scaled outputs crop correctly. The reported `scale` is the
transform-oriented mode width over the logical width (a rotated unscaled output
reports 1.0).

Wayland has **no "primary" output**. We designate the output at logical `(0,0)`
as primary/active; if none sits there, the first enumerated output. Both flags
(`is_primary` / `is_active`) are set on that one output so the JS `isPrimary`
display picker resolves unambiguously.

## Subcommand -> JSON output contract

Shapes mirror `x11-bridge` (`src/output.rs`) 1:1 and are verified against the JS
reader in `cu_linux_executor.js`. Field-name casing is **not uniform** and must
be preserved: screenshots/app-refs are camelCase; screens/windows are
snake_case.

| Subcommand | Output shape | JS reader (evidence) |
|---|---|---|
| `doctor` | contract v1 keys (see below) plus, when the compositor is reachable, `{wayland_display, compositor, globals:{virtual_pointer, virtual_keyboard, screencopy, foreign_toplevel_wlr, foreign_toplevel_ext, xdg_output, wl_output_count, wl_seat, wl_shm}}`, and always `abortWatch:{mechanism, available, reason}` and `capabilities:{overlay, overlay_alpha_modifier, overlay_fractional_scale}` | always exit 0 |
| `abort-watch` | long-running, JSON lines (see "abort-watch") | optional addition |
| `overlay` | long-running, JSON lines, cu-overlay protocol 1 (see "overlay") | optional addition |
| `screens` | `[{id, name, geometry:{x,y,width,height}, scale, refresh_millihz, is_active, is_primary}]` | `mapRustScreenToDisplay` reads `geometry.*`, `scale`, `is_primary`, `name`, `id` (-> `_bridgeId`) |
| `screenshot [--display N] [--keep-window ID]... [--mask-all]` | `{base64, width, height, displayWidth, displayHeight, displayId, originX, originY, mask?}` (camelCase) | `screenshotResultFromRust` reads `result.displayWidth`/`displayHeight`/`originX`/`originY` |
| `zoom --x --y --w --h [--display N] [--keep-window ID]... [--mask-all]` | `{base64, width, height, mask?}` | `zoom` reads `result.base64`/`width`/`height` |
| `windows` | `[{id, title, geometry, pid, desktop_file_name, resource_class, resource_name, window_role, window_type, is_dock, is_desktop, is_visible, is_minimized, is_normal_window, is_dialog, transient, transient_for, output, stacking_order, is_active, exclude_from_capture, keep_above}]` (snake_case) | `_appRefFromWindow` / `openApp` read `desktop_file_name`, `resource_class`, `is_minimized`, `is_visible`, `is_active`, `is_dock`, `is_desktop`, `title`, `id` |
| `cursor-position` | **error, exit 1** (unqueryable) | `getCursorPosition` uses Electron `getCursorScreenPoint()` instead |
| `frontmost-app` | `{bundleId, displayName}` (camelCase) | `_appRefFromCommand` reads `result.bundleId`/`displayName` |
| `app-under-point --x --y` | `null` (best-effort unsupported) | `_appRefFromCommand` tolerates null |
| `activate-window --window <id>` | `{activated: <id>}` | `activateWindow` ignores the body |
| `pointer-move --x --y` | `{action, x, y}` (camelCase) | body ignored |
| `pointer-click --x --y [--button] [--count] [--modifier ...]` | `{action, x, y}` | body ignored |
| `pointer-scroll --x --y [--dx] [--dy]` | `{action, x, y}` | body ignored |
| `pointer-drag --from-x --from-y --to-x --to-y` | `{action, fromX, fromY, toX, toY}` | body ignored |
| `left-mouse-down` / `left-mouse-up` | `{action, button, isHeld}` | body ignored |
| `key-sequence --keys <spec> [--repeat N]` | `{action, keys, repeat?}` | body ignored |
| `type --text <t> [--delay-ms N]` | `{action, text, charCount}` | body ignored |
| `hold-key --key <k>... --duration-ms N` | `{action, keys, durationMs}` | body ignored |
| `session-start [--foreground]` | `{ok:true, session:"noop"}` | `execBridge` tolerates any/empty output |
| `session-end` | `{ok:true, ended:true}` | same |

## `--display` selection

`--display <name>` matches an output's `name` (the `wl_output` connector name,
e.g. `eDP-1`, `DP-2`, or the `xdg-output` name as a fallback). The JS passes
`display._bridgeId`, which is the `id` field from `screens` (= the output name).
Default (no flag): the output at logical `(0,0)`, else the first.

## Key-spec grammar

Accepted by `key-sequence` (and each `--key` of `hold-key`). **Identical to
x11-bridge** (the parser + `CU_KEY_NAMES` / `MODIFIER_TOKENS` tables are ported
verbatim from `x11-bridge/src/input/keymap.rs`, which extracted them from
`_mapKey` in `cu_linux_executor.js`):

```
spec     := token ("+" token)*
token    := modifier | keyname
modifier := ctrl | control | lctrl | lcontrol | rctrl | rcontrol | alt | option
           | shift | lshift | rshift | super | meta | cmd | command | win | windows
keyname  := <CU key-name from table> | <single literal char>
```

- Case-insensitive. The base key is the last non-modifier token.
- **Modifier aliases:** `cmd`, `command`, `meta`, `win`, `windows` normalize to
  **`super`**; `option` -> `alt`; `control`, `lctrl`, `lcontrol`, `rctrl`,
  `rcontrol` -> `ctrl`; `lshift`, `rshift` -> `shift`. Left and right variants
  press the one left-hand modifier.
- CU key-name table (CU token -> X11 keysym name): `enter`/`return`->`Return`,
  `backspace`->`BackSpace`, `delete`/`del`->`Delete`, `escape`/`esc`->`Escape`,
  `tab`->`Tab`, `space`/` `->`space`, arrows, `home`/`end`,
  `pageup`/`page_up`->`Prior`, `pagedown`/`page_down`->`Next`,
  `capslock`->`Caps_Lock`. Anything else passes through as a keysym by char/name.

## New virtual devices

Every command creates its virtual pointer or keyboard afresh, and the device
lives only as long as the process. Sway advertises a seat's pointer and
keyboard capabilities only while some device provides them; with no physical
input (headless, nested) the new device is what adds the capability, and
clients bind `wl_pointer` / `wl_keyboard` only after they see it, so events sent
in the same burst as the device's creation reach nobody. Before creating a
device the bridge reads `wl_seat.capabilities` (`Conn::seat_has`); after
creating it (and, for the keyboard, uploading the keymap) it does a roundtrip
and, only if the capability was absent before, waits 50 ms
(`Conn::settle_new_device`). A seat with a keyboard and pointer costs one extra
roundtrip per device. When `type` moves to its next keymap page it creates the
next keyboard before destroying the previous one, so only the first one waits.

## Keymap generation

The `zwp_virtual_keyboard_v1` protocol requires uploading an XKB keymap fd
before sending keycodes; the compositor compiles it. To avoid linking
libxkbcommon (which would break the pure-Rust static build), we **generate the
XKB keymap text ourselves** (the wtype technique, hand-rolled in
`src/input/keymap.rs::generate_keymap`):

- Keys sit at their US pc105 positions where the keysym has one: Escape on
  evdev 1 (KEY_ESC), Control_L 29, Shift_L 42, Alt_L 56, Super_L 125 (with
  `modifier_map` entries), letters, digits, punctuation (an uppercase or
  shifted glyph takes its key's code when the lowercase one is not in the
  same keymap), Return, Tab, BackSpace, space, F1-F12, arrows, Home/End,
  Prior/Next, Insert, Delete. In a combo (`key-sequence`, `hold-key`)
  everything else goes to codes the US layout leaves unmapped (IntlRo 97 and
  IntlYen 132 first), then to the alphanumeric block, then to the rest, never
  to xkb 9 or a code that carries a modifier or lock in the US layout, and
  never above 255 (X11 clients). A keysym requested twice reuses its code.
- `type` spills only to **character keys**: the alphanumeric block plus
  IntlBackslash 94, IntlRo 97 and IntlYen 132 (`layout::printable`, 50
  codes). Chromium, and so every Electron app, names a key by its code alone
  and decides from that name whether it is a character key: a character on a
  code it has no name for (KEY_KPJPCOMMA 95 and up) never arrives, one on
  Backspace deletes instead, one on F1 opens Help. With the old spill order a
  text holding `g n m e b c` and `G N M E B C +` lost the capitals and the
  plus in Claude Desktop (Hyprland and sway, any layout), and `(` deleted the
  previous character in XWayland Chromium. Terminals such as foot only read
  the keymap and were never affected.
- Why: Hyprland (seen on 0.56.2) matches a virtual keyboard's keys against
  its key BINDINGS by evdev code in the user's own layout, not by the keymap
  the client uploaded. The previous sequential layout put Control_L on evdev
  1, so every Ctrl the bridge injected fired the user's Escape binds (and
  would have aborted Computer Use on the global-bind fallback); single keys
  sat on evdev 5 (`4`). Applications are not affected either way: they read
  the uploaded keymap, where every placed code carries exactly the requested
  keysym (checked with `xkbcli-interactive-wayland` in
  `tests/abort_sway.rs`). On non-US user layouts Hyprland may still see a
  different symbol for letters and punctuation (e.g. QWERTZ y/z); Escape,
  the modifiers and the named keys are layout-independent.
- Shift levels. `type` and combos without Shift: each requested keysym is
  bound at **both** shift levels of its keycode to the exact glyph, so a
  stray Shift never corrupts it (`type 'aB'` gives `a`, `B`). A
  `key-sequence` / `hold-key` combo that holds Shift: a key at its US
  position carries the US pair (`[ a, A ]`, `[ 1, exclam ]`,
  `[ Tab, ISO_Left_Tab ]`), so Shift selects the shifted symbol as on a real
  keyboard: `shift+a` gives `A`, `shift+1` gives `!`, `ctrl+shift+a` gives
  `A` with Control (^A), `shift+tab` gives `ISO_Left_Tab` (what toolkits and
  terminals expect for back-tab). Requesting the shifted glyph itself
  (`shift+A`) still gives `A`; keys without a US position (`é`, CJK) keep both
  levels equal. Until this change Shift never changed the symbol
  (`shift+a` gave `a`). Modifiers are sent both
  ways: as key events on their real keycodes, and, after every modifier press
  or release, as `modifiers()` with the depressed real-mod mask (Shift `0x1`,
  Control `0x4`, Mod1 `0x8`, Mod4 `0x40`, matching the generated
  `modifier_map`). wtype sends only `modifiers()`. wlroots (and niri on smithay
  0.7) passes virtual-keyboard keys on without updating its modifier state
  from them, so without the mask `ctrl+c` reaches the client as a plain `c`.
- The mask is compositor state that smithay does not reset when the device is
  destroyed, so `hold-key` and `pointer-click --modifier` catch SIGTERM,
  SIGINT and SIGHUP (`src/input/signals.rs`): the signal ends the wait early,
  the normal release path runs (keys up, mask 0, roundtrip) and the process
  exits `128 + signal`. SIGKILL cannot be caught.
- Named keys use their X keysym name (`Return`, `space`, `F5`); Latin-1 glyphs
  their name (`eacute`) or `U00E9`; CJK/emoji the Unicode symbol name
  (`U597D`, `U1F600`) via the keysym encoding `0x01000000 | codepoint`.
- The `key` request carries the **Linux evdev code** = XKB keycode - 8.
- `type` builds one keymap holding every *distinct* char in the text (repeated
  chars reuse a keycode). 50 distinct characters fit (one per character key,
  plus space, Return and Tab); a text with more is typed in pages
  (`keymap::type_pages`): where the next character no longer fits, the bridge
  waits for clients to catch up (a roundtrip and 50 ms, plus 1 ms per key of
  the finished page when typing at under 2 ms per key), creates a new virtual
  keyboard with the next page's keymap and destroys the old one. A new device
  rather than a second `keymap` request on the same one: Hyprland 0.56 never
  passes a replaced keymap of a virtual keyboard on to clients, so the next
  page came out as the old page's symbols. The pause is for X11 clients,
  which translate a key with the keymap current when they read it: XWayland
  Chromium read the end of a page with the next page's keymap without it.
  Known limits: on Hyprland, XWayland clients can still misread the first
  keys after a keymap change when keys come less than about 6 ms apart (the
  executor types at 12 ms; at 0 ms the old bridge was sometimes affected at
  the start of a run too). Characters outside the Basic Multilingual Plane
  (emoji) reach native-Wayland Chromium truncated to 16 bits (`😀` U+1F600
  arrives as U+F600): Chromium keeps a key's character in 16 bits, so no
  keymap can fix it; XWayland Chromium and foot get them intact. Send such
  text through the clipboard.

The keymap text is written to a `memfd` (falling back to an unlinked
`$XDG_RUNTIME_DIR` file) and uploaded with a NUL terminator, as xkbcommon
expects.

## Pointer input

`zwlr_virtual_pointer_manager_v1.create_virtual_pointer` (no seat hint - the
compositor assigns the default seat). Absolute motion uses
`motion_absolute(time, x, y, x_extent, y_extent)`. wlroots' `wlr_cursor` maps
the normalized position onto the output layout's **bounding box, including a
negative origin** (`lx = box.x + x / x_extent * box.w`). We therefore send
`(x - min_x, y - min_y)` with extents `(max_x - min_x, max_y - min_y)` over all
outputs' logical rectangles, clamped to `[0, extent - 1]`. That makes a single
global coordinate land exactly on any monitor, including ones left of / above
`(0,0)`, vertically offset, or separated by a gap; creating the pointer
per-output would restrict motion to one monitor. Every absolute positioning
(move, click, scroll, drag) goes through this mapping. Every event group is
closed with `frame()`.

- **Buttons:** evdev codes `BTN_LEFT=0x110`, `BTN_MIDDLE=0x112`,
  `BTN_RIGHT=0x111`; press+frame, release+frame.
- **Scroll:** `axis` with ~15.0 units per notch. Positive `dy` = down, positive
  `dx` = right (matching the KDE / x11-bridge convention).
- **Drag:** press, ~20 interpolated `motion_absolute` steps ~8 ms apart,
  release (mirrors x11-bridge).
- **Click modifiers** (`--modifier ctrl`): held on a virtual keyboard for the
  duration of the click burst, released after.

### Held-button mechanism

`left-mouse-down` / `left-mouse-up` are the only stateful pair. A virtual
pointer's held buttons are **released the instant the client disconnects**, so a
one-shot process cannot leave a button held. We therefore implement
`left-mouse-down` by **daemonizing a holder process**:

1. The command forks; the child `setsid()`s to detach.
2. The child opens its **own fresh Wayland connection** (proxies are not
   fork-safe), presses `BTN_LEFT` + frame, and writes its PID to a pidfile in
   `$XDG_RUNTIME_DIR` (`wlroots-bridge-lmb[-<profile>].pid`, profile-suffixed so
   multi-profile Desktop instances don't collide).
3. It then blocks on a `SIGTERM`-driven loop, servicing the connection so the
   held button stays alive.
4. The parent returns immediately with `{isHeld:true}`.

`left-mouse-up` reads the pidfile and sends `SIGTERM`; the holder releases the
button (its own disconnect also releases it as a backstop), removes the pidfile,
and exits. Both commands are idempotent: a stale/dead pidfile is ignored, and
releasing when nothing is held is not an error.

## Windows

`zwlr_foreign_toplevel_management_unstable_v1` lists toplevels with `app_id` /
`title` / `state` and supports `activate`; `activate-window` uses its `activate`
request with a `wl_seat`. **All three target compositors advertise it** - Sway,
Hyprland, and Niri (verified against niri's source: `src/protocols/foreign_toplevel.rs`
implements the `zwlr_foreign_toplevel_manager_v1` global with an `activate`
handler, in addition to `ext_foreign_toplevel_list_v1`). So on Sway/Hyprland/Niri
this bridge takes the wlr path and `activate-window` works everywhere.

The `ext_foreign_toplevel_list_v1` (staging) path is kept as a **fallback for
list-only compositors** that advertise the ext protocol but not the wlr manager.
That protocol has no `activate` (so `activate-window` errors on such a
compositor) and no state (windows report neutral state). It is not the path any
of the three primary compositors actually take, but it broadens coverage.

**Contract deviations (wlroots-specific):**

- Neither protocol exposes **geometry**. On sway and Hyprland it comes from the
  compositor IPC (see "Window geometry"); elsewhere every `WindowInfo.geometry`
  is `{0,0,0,0}`.
- `app-under-point` therefore returns **null** (best-effort unsupported) - there
  is no geometry to hit-test.
- `resource_class` and `desktop_file_name` are both set to the `app_id`;
  `resource_name` is null. `bundle_id` derivation strips a trailing `.desktop`.
- `exclude_from_capture` is always `false` (no wlroots equivalent).
- `id` is the foreign-toplevel handle's protocol object id as a decimal string
  (or, for the ext protocol, its stable `identifier` when provided).
- `frontmost-app` picks the `activated` toplevel, else the first.

**Niri note:** niri gates `wlr-screencopy`, `virtual-pointer`, `virtual-keyboard`,
and the foreign-toplevel protocols as **privileged** - it disables them for
clients that connect through a Wayland security-context (sandboxed clients). The
bridge runs as an ordinary client (launched by Claude Desktop, not inside a
sandbox), so it gets full access; a future sandboxed deployment would see these
globals disappear from the registry, which `doctor` would surface.

## Window geometry (sway, Hyprland)

The foreign-toplevel protocols carry no geometry, so `windows` reads the
compositor IPC (`src/ipc.rs`): sway `GET_TREE`, Hyprland `j/clients` +
`j/monitors`. A window gets `geometry` (global logical px, the space `screens`
uses), `output` (set only when it names a `screens` id), `pid`, `is_visible` and
an IPC-ordered `stacking_order` when its app id + title pair is unique among the
toplevels AND among the IPC windows. Two windows with the same app id and title
stay without geometry - never guessed. XWayland windows match on their X class
(what both compositors report as the toplevel app id). niri, river and others
keep the protocol-only answer (`geometry` `{0,0,0,0}`, `output` null).

- Rects: sway container `rect` (borders included, title/tab bar excluded);
  Hyprland `at`/`size` (client box, border excluded).
- `is_visible`: sway `visible` (false for hidden tabs, other workspaces,
  scratchpad, under a fullscreen view); Hyprland: mapped, not `hidden` (group
  member), on an active or open special workspace, or pinned.
- `stacking_order`: back-to-front rank. Matched windows: tiled < floating
  (sway: floating list order; Hyprland: focus recency, special workspace above
  regular) < fullscreen; every unmatched window ranks below them in
  enumeration order.

## Mask mode (`screenshot` / `zoom`)

`--keep-window <id>` (repeatable; ids from `windows`) produces an image that
shows the kept windows and nothing else: desktop, bars, notifications, other
windows and Claude's own window are #1E1E1E. `--mask-all` paints the whole
image (no IPC needed). The result gains
`mask: {mode: "keep"|"all", capture?, kept: [...], regions: [{x,y,width,height}]}`.
`kept[]` echoes `{id, appId, title, pid, visible}` (app id, title and process
id as the compositor IPC reports them in the snapshot the plan uses, never the
`windows`-time data; `pid` is null when the compositor gives none or the id
does not resolve to exactly one IPC window) so the caller can check every kept
id still names the window it listed, also among windows that share an app id. Window ids are positional: they are the
per-connection protocol ids of the foreign-toplevel handles, assigned in the
order the compositor announces its windows. Hyprland announces them in its
window list order, which changes when focus changes, and an id is recycled
when a window closes. The caller must list `windows` right before a masked
call (no input in between) and check `kept[].appId` and `kept[].pid`. Plus:

- `shown`: its pixels are in the image;
- `reason` when not shown: `other_workspace` (also a closed Hyprland special
  workspace), `minimized` (sway scratchpad, an unmapped Hyprland client, a
  toplevel in the minimized state), `other_output` (drawn, but not on the
  captured output), `covered` (output mode: the cut left nothing; both modes:
  on a shown workspace but not drawn - a hidden tab or group member, on sway
  a window under a fullscreen view);
- `coveredBy`: app ids (`unknown` without one) of other windows and
  `layer:<namespace>` of Hyprland top/overlay layer surfaces whose rect meets
  the window's and that may be above it.

Toplevel mode adds `children: [{address, pid, parent, rect}]` (the drawn
override-redirect XWayland windows, `parent` = the kept id they belong to)
and `childrenSkipped` (a count; nothing else about them is reported).

Keep mode needs the sway or Hyprland IPC (`src/ipc.rs`) and has two ways to
make the image. `mask.capture` and `doctor.screenshot_mask_mode` say which.

### Toplevel capture (`capture: "toplevel"`, `src/wincap.rs`, Hyprland)

Each kept window that the Hyprland IPC reports drawn on the captured output
(mapped, not a hidden group member, on a shown workspace or pinned) is
captured on its own and drawn back to front (IPC stacking) onto a #1E1E1E
canvas the size of the output image, at its client area (`at`/`size`).
`regions` are these areas. Per-window capture renders the window's own
surface tree into a buffer cleared to transparent: no layer surfaces, no
other windows, no cursor, no border, shadow, rounding, blur or compositor
opacity (Hyprland renders the window "standalone": `renderdata.blur` and the
compositor alphas are forced off, both protocols go through
`CScreenshareFrame::renderWindow`). Client alpha is blended over the canvas
(premultiplied); measured on Hyprland 0.56.2 with a half-transparent client
over a high-contrast window and over the wallpaper, blur on/off, xray on/off,
`new_optimizations` on/off and compositor opacity 0.6: the exported pixels
are identical either way. A kept window that something covers on screen is
shown whole, `coveredBy` naming what covers it, and the caller's hit test
still refuses clicks there; this includes a tiled kept window under another
window's fullscreen view, which Hyprland reports as on a shown workspace. A
kept window that is not drawn in that sense (other workspace, closed special
workspace, hidden group member, unmapped, minimized, other output) is never
captured: the compositor would render a window on an inactive workspace if
asked, so the IPC visibility gate decides.

Protocols, in order of preference (`wincap::select`):

1. `ext_image_copy_capture_manager_v1` with an
   `ext_foreign_toplevel_image_capture_source_manager_v1` source built from an
   `ext_foreign_toplevel_handle_v1` (Hyprland 0.54+);
2. `hyprland_toplevel_export_manager_v1` v2,
   `capture_toplevel_with_wlr_toplevel_handle` (Hyprland, also before 0.54),
   on an upright output only: its buffer carries no transform, so a rotated or
   flipped output takes ext or the output cut;
3. otherwise the output cut below. sway always takes the output cut (see
   Future work).

**`WLROOTS_BRIDGE_MASK_CAPTURE`** (environment of the bridge process; not in
`--help`) picks the keep-mode path:

- unset or empty: the default above;
- `output`: the output cut, always allowed (the workaround when per-window
  capture fails on a Hyprland setup);
- `ext`: per-window ext capture (also reaches the sway ext path);
- `hyprland`: the Hyprland export (Hyprland only, upright outputs only).

Values are exact and lower-case. Any other value, or a path this compositor
or output cannot use, makes every masked `screenshot` / `zoom` fail closed
(exit 1, the error names `WLROOTS_BRIDGE_MASK_CAPTURE`); it never disables
masking and never yields an unmasked image. `doctor` then still reports
`screenshot_mask: true`, with `screenshot_mask_mode` and
`screenshot_mask_protocol` null. Unmasked captures ignore the variable.
`doctor` reports the path for an upright output.
`WLROOTS_BRIDGE_MASK_DEBUG=1` prints stderr lines per drawn window (rect,
buffer size, placement), per plan read and per settle retry.

Which handle captures a kept IPC window: the window address from
`hyprland_toplevel_mapping_v1` where it is advertised (wlr and ext handles both
map to the address `hyprctl -j clients` reports); else, ext handles only, sway's
`foreign_toplevel_identifier` from `GET_TREE` (= the ext handle's
`identifier`); else app id + title, which must be unique among the IPC windows
and name exactly one open handle. The same mapping decides which IPC window a
kept id is, in both modes, so two windows with the same app id and title can be
kept apart where the mapping protocol is advertised (verified on Hyprland
0.56.2). Without it, keeping two windows with the same app id and title is
refused in toplevel mode (no handle can be told apart). Matching by address
also requires the IPC window's class to equal the handle's app id (an address
is reused after a window closes), and before every IPC read the bridge
dispatches pending events and refuses when a kept handle has closed.

Placement: the origin is the client area's origin times the output's
pixel/logical ratio, rounded half up (as the compositor rounds a scaled box).
Hyprland delivers the window at its current size times the output scale,
rounded, so the buffer is drawn 1:1 when its size lies within one pixel of the
area's inward- and outward-rounded pixel size (no resampling at 1.25/1.5;
measured: a 1261 px wide window at 1.5 gives a 1892 px buffer, a floating GTK4
dialog with client-side decorations gives exactly its window geometry). A
buffer outside that range, or an ext frame that fails with
`buffer_constraints`, means the window is still resizing or animating (the IPC
reports the goal, the buffer the current size). Resampling would put pixels
where clicks do not land, so the bridge waits 80 ms (`SETTLE_STEP`) and starts
the attempt over (new plan, new captures, the same before/after check), for
up to 800 ms from the first mismatch (`SETTLE_MAX`; Omarchy's longest window
animation is `windowsIn` at 410 ms) and never past the 4 s capture budget.
Only a window that still does not match then makes the whole call fall back
to the output cut (`capture:"output"`). One debug line per retry and one when
it gives up. A plan that changes between before and after still gets one more
attempt and is then refused, as before. An ext frame's `transform` is undone first. `zoom`
crops the composed canvas exactly as it crops an output capture, so its
region and click coordinates are unchanged.

Window buffers are validated before allocation: each side positive and at
most four times the output image's long side (at most 32768), a stride of
`4 * width` to `4 * width + 1024`, and `stride * height` within a wl_shm pool.

XWayland override-redirect windows (menus, dropdowns, tooltips) are not
toplevels and plain per-window capture loses them. On Hyprland they are IPC
clients with the pid of the X client connection that created them: Hyprland
0.56 reads it once per X window through the X Resource extension
(`xcb_res_query_client_ids`, `XCB_RES_CLIENT_ID_MASK_LOCAL_CLIENT_PID`,
`src/xwayland/XSurface.cpp`), not from the `_NET_WM_PID` property (verified:
`xprop -set _NET_WM_PID` on another client's window does not change the pid
`hyprctl` reports). Without XRes the pid is unknown and nothing is attributed.
One process often owns windows of several apps (LibreOffice, a browser and its
web apps, Wine), so such a window is drawn only when:

- it is visible, XWayland, without a class (X11 menus, dropdowns and
  tooltips carry no `WM_CLASS`; Hyprland's IPC has no override-redirect
  flag, so this is the IPC-side signal), on the captured output, and no
  toplevel handle names it;
- a drawn kept XWayland window has its pid, and its rect meets or touches
  that kept window's area (`parent`);
- every other IPC window of that pid, on any workspace, visible or not, is
  kept or is itself such a child-like window.

Otherwise it is skipped and counted in `childrenSkipped`. No child at all is
drawn in an attempt whose toplevel handle list may be stale: a toplevel
appeared after the handle list was taken, or (identity by address) an open
handle has no address. A window with a class is never a child, so a new
window of the same process blocks the children instead of being drawn. Drawn ones are
exported by window address (`hyprland_toplevel_export_manager_v1.capture_toplevel`,
low 32 bits of the address, refused when two windows share them) and listed in
`children`. X11 itself does not isolate clients: any X client can draw into
another client's window, which no compositor-side attribution can see.

Fail closed, no image: no IPC, an unknown id or a kept window without an
unambiguous IPC match or capture handle, an address whose window is now
another app, a kept handle that closed, a visible window without geometry,
a capture the compositor fails or stops, a buffer format other than 8-bit RGB
(`XRGB8888`, `ARGB8888`, `XBGR8888`, `ABGR8888`, else `BGR888` or `RGB888`;
10-bit formats are refused with the offered list), a buffer outside the limits
above, no frame within the
4 s budget shared by all windows of the call (Hyprland holds frames while a
screencopy permission is pending under `ecosystem:enforce_permissions`), and
a plan that differs before and after the captures (one retry). The comparison
covers what decides the image: each drawn window's identity (address /
identifier), app id, rect, visibility and hidden reason, workspace and output,
the draw order, the kept regions and per-window verdicts; titles and focus
recency that does not reorder the drawn windows do not count. A kept window
that is not drawn is reported, not captured; a result where no kept window is
shown is a well-formed all-#1E1E1E image whose `kept[]` says why.

What the image can contain besides the kept windows' own surfaces: their
xdg_popups inside the window (clipped at the window box:
`popups_outside_window` in `doctor.screenshot_mask_gaps`) and the drawn
override-redirect children above. Windows, layer surfaces and popups of
other apps are not captured; the one exception left is X11's own lack of
isolation above (`xwayland_unmanaged` is listed where children cannot be
attributed at all).

### Output cut (`capture: "output"`)

The composited output is captured and everything but the kept windows'
visible regions is painted over. A kept window's region is its IPC rect minus
every other visible window that may be above it (only a tiled window on the
same workspace under a floating or fullscreen kept window is known to be
below; floating-over-floating is always cut), minus Hyprland layer surfaces on
the `top`/`overlay` levels (except the caller's own overlay, see "The caller's
own overlay"), minus the four `decoration:rounding` corner squares
on Hyprland. The regions are mapped onto the captured image, which is already
in logical orientation (the output transform is undone first), with exact
integer math, rounding kept areas inward, so a partly covered pixel is masked
(1.25/1.5 scales included). `regions` are these cut regions; a kept window
whose cut leaves nothing on the captured output is `shown:false`,
`reason:"covered"` with its `coveredBy` (for example Omarchy's notification
host, a transparent full-output `omarchy-notifications` overlay layer while any
notification shows).

The IPC is read before and after the copy; the frame is used only when both
give the same plan (one retry). Fails closed as above. A kept window that is
not visible keeps nothing.

Not masked when drawn over a kept window (`doctor.screenshot_mask_gaps`):
popups/menus of any app (not in either IPC), on sway also layer-shell
`top`/`overlay` surfaces (notifications) and unmanaged XWayland windows (X
menus, tooltips). A kept app's own popups are masked where they extend beyond
its rect. Also inherent: a translucent kept window shows what is beneath it, and
Hyprland reports animation goals, so a window mid-animation is masked at its
final position.

## cursor-position

**Not queryable on Wayland**: no protocol exposes the global pointer position
without input focus. The command exits 1 with a clean error. The JS executor
uses Electron's `getCursorScreenPoint()` on this path anyway, so this is never a
functional gap.

### The caller's own overlay

`wlroots-bridge overlay` (see "overlay") puts a full-output, transparent,
click-through layer surface on the `overlay` level.

- Per-window capture (`capture:"toplevel"`, the Hyprland default): no layer
  surface is ever in the image, so the overlay cannot hide or reveal anything;
  the kept windows come without rim or arrow.
- Output cut (`capture:"output"`: sway's default, Hyprland without a
  per-window protocol, `WLROOTS_BRIDGE_MASK_CAPTURE=output`, or the fallback
  after a window did not settle): on Hyprland the overlay, subtracted like any
  other layer surface, would leave no kept pixel on its output
  (`shown:false`, `coveredBy: ["layer:claude-cu-overlay"]`).

The parse of `j/layers` (`ipc::parse_hypr`) therefore leaves a surface out of
`Snapshot::overlays` (so it is neither cut nor named in `coveredBy`) when
`own_overlay::is_own_overlay(namespace, pid)` holds, which requires ALL of:

1. the namespace is exactly `claude-cu-overlay` (cu-overlay's
   `backend::layer_shell::NAMESPACE`, not a copy);
2. the bridge has a caller: `getppid()` > 1. Claude Desktop runs every bridge
   command directly from its main process (`execFile`); the overlay must be
   spawned directly from that same process (as `abort-watch` is);
3. `j/layers` reports the surface's pid (Hyprland takes it from the Wayland
   client's socket credentials, so a client cannot choose it), and that pid is
   the caller itself or a process whose parent (`/proc/<pid>/stat` field 4) is
   the caller: the app's own `wlroots-bridge overlay`, a sibling of the
   capturing bridge. A grandchild (a shell an agent started, a process an MCP
   server forked) does not qualify.

Safety argument (same shape as x11-bridge's `--ignore-window`): looking through
a surface only removes one cut. A kept region is still the kept window's rect
minus every other window, every other layer surface and the rounded corners, so
nothing outside the kept windows is ever kept and no non-kept window is
revealed. Over a kept window the image shows what was composited there: the
window plus the overlay's own rim / arrow pixels. A false positive can only let
a direct child of the app draw over a kept window; a false negative (pid
missing, an unexpected spawn chain, a `j/layers` without `pid`) masks the kept
window under the overlay, i.e. fails closed into the behavior before this rule.
Not checked on purpose: the binary of the owning process (a package upgrade
while the app runs would make every masked capture black until the overlay is
restarted).

sway: `GET_TREE` lists no layer surfaces (`screenshot_mask_gaps:
layer_shell_top_overlay`), so on the output cut the overlay never cut a kept
window and the rule is not consulted; the masked image is the kept windows
(rim and arrow over them) and #1E1E1E elsewhere. With
`WLROOTS_BRIDGE_MASK_CAPTURE=ext` the kept windows come without the overlay. niri, river and others have no window-geometry
IPC: `--keep-window` fails as before, `--mask-all` is unaffected.

Enumeration (`windows`, `frontmost-app`, `app-under-point`) reads
foreign-toplevel plus the window IPC, neither of which contains layer
surfaces, so the overlay changes none of them (`app-under-point` stays `null`
on Wayland).

## overlay (optional contract addition)

`overlay` runs `cu_overlay::run(stdin, stdout)` and returns its exit code
straight from `main`, before the one-shot dispatcher (like `abort-watch`), so
nothing else can write to stdout. The crate owns the protocol, the renderer,
its own Wayland connection and parent death (`PR_SET_PDEATHSIG` = SIGTERM plus
a 500 ms check of `CLAUDE_CU_PARENT_PID` by pid + start time, else of
`getppid`); the bridge sets no signal handler or death signal of its own for
this subcommand, so there is no double handling. Exit codes and the protocol:
cu-overlay's README.

`doctor` adds `capabilities` (always present, all false when the compositor is
unreachable), from the registry sweep it already does (no extra round trip):

- `overlay`: `zwlr_layer_shell_v1` is advertised;
- `overlay_alpha_modifier`: plus `wp_alpha_modifier_v1` (fades, capture hide);
- `overlay_fractional_scale`: plus `wp_fractional_scale_manager_v1` and
  `wp_viewporter` (crisp buffers at fractional scales).

### To verify on a real Hyprland (VM)

1. `hyprctl -j layers` with the overlay shown lists it on level 3 with
   `"namespace": "claude-cu-overlay"` and a `pid` equal to the overlay
   process (not 0, not missing; older Hyprland releases may lack `pid`, which
   fails closed).
2. With Claude Desktop running Computer Use, the screenshot bridge's parent and
   the overlay's parent are the same pid (`ps -o pid,ppid,args -C
   wlroots-bridge`); if the app ever spawns either through a wrapper or a
   utility process, the rule refuses and masked captures go black under the
   overlay.
3. A masked `screenshot --keep-window <id>` with the overlay up shows the kept
   window (plus rim / arrow over it), everything else #1E1E1E; the same with a
   notification over the kept window still masks the notification.
4. A `claude-cu-overlay` surface started by something that is not a child of
   the app (e.g. `cu-overlay-demo` from a terminal) still blacks the kept
   window out (refused).
5. `doctor` reports `capabilities.overlay: true` and the two optional flags as
   the compositor advertises them; the overlay is click-through (a click at the
   arrow reaches the window below).
6. The overlay itself (rim, arrow) renders at the right place on a scaled and a
   rotated monitor (cu-overlay's own checklist).

## CLI contract v1

The bridge implements the Computer Use bridge CLI contract v1
(<https://github.com/patrickjaja/claude-desktop-extra/blob/master/docs/computer-use-bridge-contract.md>).

- `doctor` always exits 0. Required keys: `contract:1`, `bridge:"wlroots-bridge"`,
  `version`, `backend:"wlroots"`, `session_match`, `backend_reachable`,
  `backend_error`, `session_supported:false`, `restore_token_present:false`,
  `restore_token_path:null`, `daemon_running:false`, `session_socket:null`.
  `session_match` is true when `WAYLAND_DISPLAY` is set, the connection works and
  the compositor advertises `zwlr_virtual_pointer_manager_v1`,
  `zwp_virtual_keyboard_manager_v1` and `zwlr_screencopy_manager_v1`. The
  desktop app additionally gates its wlroots tier on `SWAYSOCK` /
  `HYPRLAND_INSTANCE_SIGNATURE` / `NIRI_SOCKET`; the bridge does not, so a
  protocol-capable compositor outside those three still reports a match.
- `session-start` -> `{"ok":true,"session":"noop"}`; `session-end` ->
  `{"ok":true,"ended":false,"daemon":"none"}`; `forget-session` ->
  `{"ok":true,"ended":false,"daemon":"none","token_removed":false,"token_path":null}`.
  There is no daemon and no grant, so none of them has side effects.
- Additive `doctor` key `abortWatch` (optional contract addition): `{mechanism:"sway"|"hyprland"|null,
  available, reason, stale, skippedKeyboards, consumes}`. Short read-only IPC
  requests only (no subscription, no `eval`), bounded at 1.5 s; unavailable
  with a reason when the user binds a bare Escape or the compositor has no
  runtime binding API.
- Additive `doctor` keys: `window_geometry` (sway/Hyprland IPC answered and a
  foreign-toplevel protocol is advertised), `screenshot_mask` (`window_geometry`,
  the full mask IPC read succeeded and screencopy is advertised),
  `screenshot_mask_mode` (`"toplevel"` | `"output"`), `screenshot_mask_protocol`
  (`"ext-image-copy-capture-v1"` | `"hyprland-toplevel-export-v1"` | null) and
  `screenshot_mask_gaps` (see "Mask mode"; they follow
  `WLROOTS_BRIDGE_MASK_CAPTURE`). All false/empty/null elsewhere. `globals`
  also lists `image_copy_capture`, `toplevel_capture_source`,
  `hyprland_toplevel_export` and `hyprland_toplevel_mapping`.
- Additive `doctor` key `capabilities: {overlay, overlay_alpha_modifier,
  overlay_fractional_scale}` (see "overlay").
- Additive `doctor` key `quickWrite` (optional contract addition, see
  "quick-write"). It reads the version and the configuration and changes nothing.
- Every coordinate flag accepts negative values (layouts can start left of or
  above the origin).
- `tests/contract.rs` runs these checks against the binary without a compositor.

## abort-watch (optional contract addition)

Long-running Escape watcher. The protocol half (stdout `ready` / `abort` /
`ack` / `error` lines, stdin `suspend` / `resume`, signals, parent death, exit
codes 0 / 1 / 2, `SharedBinding`) is the `cu-abort-watch` crate; `src/abort/`
is the compositor half. The backend follows the HOST compositor:
`SWAYSOCK` that accepts a connection -> sway, else `HYPRLAND_INSTANCE_SIGNATURE`
-> Hyprland, else an `error` event and exit 2 (nothing created): "no runtime
binding API on <niri | first XDG_CURRENT_DESKTOP entry | this compositor>", or
"SWAYSOCK is set but sway does not answer".

Rule for every step: a compositor reply that is not exactly the documented
success (sway `success: true` per command, Hyprland `ok`, a bind that then
shows up in `j/binds`, a known `j/status` shape) undoes what was done and
exits 2. Unverified means not armed.

Escape and applications: with sway's default keyboard grouping a device-scoped
bind runs and the focused app still gets the key (the group passes it on). With
`seat * keyboard_grouping none` sway consumes it (both measured on 1.12).
Hyprland binds are non-consuming: Escape aborts AND reaches the app.
`doctor.abortWatch.consumes` reports this (sway: read from the configuration,
grouping changed at run time is not seen; `false` Hyprland
0.55+, `null` when the version cannot be told).

### sway (`src/abort/sway.rs`)

- Physical keyboard = `GET_INPUTS` entry with `type: keyboard` that is not an
  injector: name `wlr_virtual_keyboard_v1` (every `zwp_virtual_keyboard_v1`
  client, this bridge included; identifier `0:0:wlr_virtual_keyboard_v1`),
  `virtual keyboard` (older wlroots), or a name containing `ydotool`.
  Remappers that carry the user's keys through uinput (keyd, kanata) count as
  physical.
- Bind, one per keyboard, batched with `; `:
  `mode default bindsym --input-device=<id> --no-repeat --inhibited Escape nop claude-cu-abort`.
  Unbind: `mode default unbindsym --input-device=<id> --no-repeat --inhibited Escape`.
  The `mode default` prefix puts the bind into the default mode from any mode
  without a `mode` event. Fallbacks, learned on the first bind and kept in the
  record: without `--no-repeat` when sway rejects it (repeat is then
  debounced), without the prefix when sway rejects it AND the current mode is
  `default` (otherwise arming fails).
- Identifiers with characters sway's command parser treats specially (`;` `,`
  `'` `$` braces `#` ...): `bindsym "--input-device=<id>" ...` without the
  prefix (sway 1.12 keeps quotes literally inside `mode default ...`), so
  only while sway is in the default mode; otherwise on the next `mode` event
  to `default`. Identifiers with `"` or `\` are never bound (sway keeps
  backslash escapes literally inside quotes, tested on 1.12): logged, listed
  in `doctor.abortWatch.skippedKeyboards`, and arming fails when no physical
  keyboard can be bound.
- Events (`SUBSCRIBE ["binding","input","mode","workspace","shutdown"]`, made
  before binding): `binding` with command `nop claude-cu-abort` -> abort;
  `input` `added` physical keyboard -> bound (once across holders); `mode`
  `default` -> keyboards still missing are bound; `workspace` `reload` -> the
  user-binding check runs again, then everything is re-bound (an identical
  `bindsym` overwrites, so every holder doing it is harmless); a reload that
  brings a user Escape binding empties the record (sway already dropped our
  binds) and ends the watcher (error, exit 1); `shutdown` or a closed socket
  -> error, exit 1.
- Mode quirk (sway 1.12, measured): an Escape in a mode whose Escape binding
  switches to `default` (the stock `resize` mode) produces: mode change ->
  binding run of the user's binding -> binding run of ours (sway evaluates the
  same press again in `default`). A binding event of ours within 100 ms after
  a mode change or another Escape binding run is dropped, so leaving `resize`
  with Escape does not abort.
- User binding check: sway has no request that lists bindings. `GET_CONFIG`
  returns the main config text (includes not expanded); `src/abort/swayconf.rs`
  re-reads it like sway: `\` continuations, `#` comments, `{ }` blocks,
  `set $var`, `include` (sway variables, `~`, `$ENV` of the sway process from
  `/proc/<pid>/environ` via `SO_PEERCRED`, `*`/`?` globs, relative to the
  including file; regular files only, so a FIFO cannot hang arming; the whole
  read has a 2 s deadline). A `bindsym` of a bare `Escape` (or `0xff1b`) /
  `bindcode 9` that lands in the `default` mode and is not removed by a later
  `unbindsym`/`unbindcode` blocks arming. Not seen: bindings added at runtime
  with `swaymsg bindsym`, and include files this process cannot read
  (logged).
- A user binding with OUR signature (`--input-device=<id> --inhibited
  Escape`; sway's `binding_key_compare` ignores `--no-repeat`) would be
  removed by our unbind. Every unbind (last holder, stale cleanup) skips such
  ids. The first holder clears stale binds BEFORE refusing for a user
  binding, because a stale device bind would shadow the user's own Escape.

### Hyprland (`src/abort/hypr.rs`)

All Hyprland strings live in `hypr::cmd`.

- Dialect: `j/status` (read-only; an `eval` probe would clear the user's
  config error list: `eval` runs `m_errors.clear()`).
- With a Lua config, arming and disarming (and every re-bind) go through
  `eval`, which clears the config-error list Hyprland shows the user
  (verified on 0.56.2). There is no other runtime bind API in Lua mode, so
  this is unavoidable: a config error the user has not fixed yet disappears
  from the error bar when Computer Use starts or stops (it comes back on the
  next config reload). hyprlang (`keyword`) does not do this. `configProvider: lua`
  -> Lua; `hyprlang` -> hyprlang 0.55/0.56; the exact reply `unknown request`
  -> hyprlang 0.54 or older; anything else -> not armed. Note that every Lua
  bind/unbind `eval` still clears that error list (unavoidable: `eval` is the
  only runtime bind API in Lua mode).
- Physical keyboard = `j/devices` `keyboards[].name` not starting with
  `hl-virtual-keyboard` (Hyprland's name for every virtual keyboard, plus
  `-<process>` with `misc:name_vk_after_proc` and `-N` for duplicates) or
  `virtual-keyboard`, and not containing `ydotool`.
- Lua bind (option keys of `hlBind` identical at v0.55.0, v0.56.0, v0.57.2):
  `eval local t = __claude_cu_abort or {}` / `__claude_cu_abort = t` /
  `t[#t + 1] = hl.bind("EsCaPe", hl.dsp.event("claude-cu-abort"), { non_consuming = true, dont_inhibit = true, description = "claude-cu-abort", device = { inclusive = true, list = { "<kbd>", ... } } })`.
  Unbind: `eval for _, b in ipairs(__claude_cu_abort or {}) do if tostring(b) ~= "HL.Keybind(expired)" then pcall(function() b:remove() end) end end` / `__claude_cu_abort = nil`.
  The `tostring` guard is load-bearing: when something else removed our bind
  (a user's `hl.unbind("escape")` lower-cases and so removes ours too, or a
  config tool), the stored object is expired, and on 0.55/0.56 `remove()` on
  an expired object dereferences null (`getKeybindFromUserdata` returns an
  always-set optional): Hyprland crashes with SIGSEGV (reproduced on 0.56.2),
  and `pcall` cannot catch that. `__tostring` is null-safe in 0.55, 0.56 and
  0.57, so it is the only method ever called on a stored object before
  `remove()`; every Lua removal (disarm, stale cleanup, heal, device re-sync,
  re-bind after a run-time removal) goes through this one string.
  On 0.55/0.56 `remove()` erases every bind with the same key STRING and
  mods (0.57 removes only the object), hence the `EsCaPe` spelling: the
  user's `escape` binds in submaps are never hit. `hl.unbind(...)` is never
  used (it normalizes case).
- hyprlang bind (single-character flags in any order; `n` non-consuming, `p`
  bypass inhibitors, `k` per-device (0.55+), `d` description):
  `keyword bindnpkd , EsCaPe, <kbd> <kbd>, claude-cu-abort, event, claude-cu-abort`;
  on `bind: invalid flag` (no `k`, 0.54 and older):
  `keyword bindnpd , EsCaPe, claude-cu-abort, event, claude-cu-abort`, then
  `keyword bindnd , ...` if `p` is unknown too (global, `syntheticSafe:
  false`). Unbind: `keyword unbind , EsCaPe` (exact key string: ours only).
- Confirmation: after the first bind the bind must appear in `j/binds`
  (description / `event` arg `claude-cu-abort`), else undo and exit 2.
- socket2: `custom>>claude-cu-abort` -> abort; `configreloaded>>` -> when our
  bind is gone from `j/binds`, re-check user binds, then re-bind (not while
  any holder suspends the global bind). No hot-plug event exists, and nothing
  reports a bind removed at run time (a user's `hl.unbind("escape")`,
  `keyword unbind`, a config tool), so every 2 s (by elapsed time: steady
  socket2 traffic does not starve it) `j/devices` and `j/binds` are re-read:
  when the keyboard list changed or our bind is missing, the guarded unbind
  runs (clearing the Lua table) and the bind is made again.
- Messages name a conflicting user bind by its `description` when it has one
  (every Lua bind reports its dispatcher as `__lua <ref>`).
- `suspend` / `resume` act only on the global bind and are counted across
  holders in `<instance>-suspended`: the first suspender unbinds, the last
  resumer binds again. A watcher that exits while suspended resumes first.
- User binding check: `j/binds` (live): a bind that is not ours, modmask 0,
  key `escape` (any case) or keycode 9, in the global submap or
  `submap_universal`; plus, from the plain-text `binds` (only 0.57+ prints
  `flags:`), an Escape bind with `ignore_mods` at any modmask. Before 0.57
  `ignore_mods` is not visible.

### Shared binds

One holder set per compositor INSTANCE:
`$XDG_RUNTIME_DIR/claude-cu-esc/sway/i<fnv64 of the canonical SWAYSOCK path>/`
and `.../hyprland/<instance signature>/` (hashed when it is not a plain file
name), created through `SharedBinding::for_mechanism` (checks `claude-cu-esc`
and `<mechanism>`) and `SharedBinding::in_dir` (checks the instance dir). Two
sways (second VT, nested) or two Hyprlands of one user never share holders.

Used through `lock()`: the first holder clears stale binds when `pruned() > 0`
or a record exists, checks the user's bindings, writes the record (intent),
registers, then binds (on failure: undone, unregistered). The record
`bound.json` holds the spelling variant and the bound devices; the last
holder's `release` unbinds from it and deletes it (keeps it, listing what is
left, when a quoted sway identifier could not be unbound outside the default
mode). Event-thread actions (hot-plug, reload, poll, mode) take the lock and
do nothing once this holder is no longer registered. Every IPC request has a
1.5 s timeout; the event subscription blocks without a timeout and is shut
down by `disarm`.

Heal: `abort-watch` with stdin already at EOF arms (as first holder when the
others are dead: stale binds and record cleared), then disarms and exits 0.
`doctor.abortWatch.stale` is true when the instance directory has a record or
holder files but no live holder (read-only check: taking the lock would prune
the holder files the next first holder needs; a reused pid counts as live).

Presses within 1 s of the previous event are one press (debounce), covering
key repeat without `--no-repeat` and duplicate binds left by a crash.

### To verify on a real Hyprland (VM), worst wrong assumption first

0. Never crash the compositor (seen on 0.56.2 before the guard: SIGSEGV,
   Hyprland restarted in safe mode): arm; run `hyprctl eval
   'hl.unbind("escape")'` (removes our bind too); `tostring(__claude_cu_abort[1])`
   is `HL.Keybind(expired)`; within 2 s the watcher logs "removed at run
   time" and binds again; disarm; Hyprland keeps running. Repeat with
   disarm right after the `hl.unbind` (before the poll). 0.55: same.
1. Removal stays ours (a wrong assumption deletes the user's Escape binds):
   with a user `bind = , escape, submap, reset` inside a submap (both
   dialects), arm and disarm, then `hyprctl binds -j` still lists it. Lua
   0.55/0.56: confirm `remove()` matches the stored key string `EsCaPe`
   exactly; 0.57: only the object.
2. Non-consuming (a wrong assumption takes Escape from apps): a physical
   Escape closes a dialog in the focused app AND produces
   `custom>>claude-cu-abort`; same with an app that inhibits shortcuts
   (`dont_inhibit` / `p`).
3. Virtual keyboard name (a wrong assumption lets the model's Escape abort
   the turn): `hyprctl devices -j` while `wlroots-bridge key-sequence` runs
   shows `hl-virtual-keyboard...`; `key-sequence --keys escape` produces NO
   `custom>>claude-cu-abort`; no physical keyboard name starts with it.
4. Device scoping works (a wrong assumption = no abort at all): the
   inclusive `list` / hyprlang device list matches `devices` names; the
   `EsCaPe` key resolves to Escape.
5. `j/status` shape per version (`configProvider` `lua` / `hyprlang`; 0.54:
   `unknown request`); otherwise abort-watch refuses to arm.
6. Lua: the multi-line `eval` answers `ok`; `__claude_cu_abort` survives
   between `eval` requests; what `hyprctl reload` does to the binds and the
   Lua global (stale and reload paths).
7. hyprlang 0.55/0.56: `keyword bindnpkd` accepted with a space-separated
   device list; 0.54: `bindnpkd` answers `bind: invalid flag`, `bindnpd` and
   `keyword unbind , EsCaPe` work.
8. `j/binds` reports our bind with `description: claude-cu-abort` (arm
   confirmation) and `submap_universal` as a string; 0.57 text `binds` has
   the `flags:` line with `ignore_mods`.
9. `configreloaded>>` arrives on socket2 after `hyprctl reload`.
10. Bridge key codes (keymap change): `key-sequence --keys ctrl+a` reaches
    the app as ^A and fires NO Escape bind (neither one scoped to the
    bridge's virtual keyboard nor an unscoped one); `key-sequence --keys
    escape` fires no bind scoped to a physical keyboard; `type` with shifted
    and non-ASCII text (`Hi! é 好 😀`) arrives unchanged.
11. Still untested on a VM: an app that inhibits shortcuts (`dont_inhibit`),
    keyboard hot-plug, Hyprland 0.54 (global fallback, `unknown request`
    status), 0.55 and 0.57 specifics, the hyprlang physical-key path.

## quick-write (optional contract addition)

`src/quick_write/`: `proto.rs` (wire types), `hold.rs` (key names, delays, stray:
a pure state machine), `backend.rs` (the compositor trait), `sway.rs`, `hypr.rs`,
`hypr_conf.rs` (`hyprland.conf`), `umbriel.rs`, `wayfire.rs`, `niri.rs`, `niri_conf.rs`
(reads the user's niri configuration, writes ours), `activity.rs` (input reports,
Umbriel and Wayfire), `strays.rs` (keys among them, Umbriel), `lockers.rs` (is the
screen locked?), `clipboard.rs` (data-control), `probe.rs` (identity and verdict), `records.rs`
(who has what in the compositor), `guard.rs`, `lease.rs`, `mod.rs` (threads, HUD
placement, exit paths). `proto.rs` and `hold.rs` depend on nothing else here.

- **Hold.** 400 ms for `dictate`, 250 ms for `talk` / `card`, counted from the
  last key of the combination; a shorter press is no event. A first key without
  a role of its own waits 1 s for the second. Keys that are no modifiers never
  pair: another hold key pressed while one is down is another key. Where a
  compositor only knows that some Ctrl is down, the key that was seen going down
  first says which. A hold always ends: with the
  release, a stray, a reload, a session lock, or after 125 s.
- **Stray and release.** Everywhere but on sway the real release after a stray is
  reported. sway forgets it, so there the hold's `down:false` follows the stray at once, and no
  hold starts when the other keys could not be watched within 150 ms (an `error`
  event says so).
- **Binds.** How they are made and what can go wrong is in the module texts of
  `sway.rs` and `hypr.rs`. The two rules that matter: on sway a release bind is
  never removed or replaced, not even after the end (sway may point at it), on
  Hyprland our binds never share mask and key with a bind of the user.
- **Keys that are no modifiers** (F8, Pause, Menu ...; measured on every backend
  with F1, F8, F10, F13, F24, Pause, Scroll Lock, Insert and Menu) would act in
  the application at every dictation, so they are taken from it. sway: a second
  bind without a device, which consumes the press; it has no release bind for the
  reason given under "What stays on sway", and a virtual keyboard's F8 is taken too.
  Hyprland: the press bind consumes, has the empty modifier mask (Alt+F8 stays the
  application's) and is `auto_consuming`, because 0.57 withholds every other key from
  the application while the key of a plain consuming bind is down (measured on
  0.57.2, not on 0.56.2). A second bind of the same code reports it as another key
  during the hold of a modifier; its mask leaves out Shift, or removing it would
  remove the release bind. Umbriel: like the others, binds take there anyway. niri:
  without `pass-through`. Wayfire: below.
- **F13 to F24.** Most keymaps call them `XF86Tools`, `XF86Launch5` to `9`,
  `XF86AudioMicMute` and so on, and other keys send some of those too. Where binds
  go by key code that does not matter. niri binds by symbol: a key whose symbol is on
  another key as well is refused (`not-on-keyboard`; F13 and F20 on the usual
  keymaps). Umbriel binds by symbol and is not checked for that, so they are not
  offered there, although the binds work.
- **Which compositor** (`detect`; the order is in the README). A program started
  from another session's terminal inherits that session's variables. The sockets of
  Umbriel, niri and Wayfire have the display in their name, which settles it: such
  a socket, if it answers, comes first. sway's and Hyprland's have not, so they keep
  the order of `abort-watch`. `abort-watch` serves neither Umbriel, Wayfire nor
  niri and does not look for them.
- **Other keys without a bind** (Umbriel, Wayfire). Their binds always take the key
  from the application, so binding the other keys would lose them.
  `ext_idle_notifier_v1` version 2 with a timeout of 0 reports every input event,
  whoever gets it, without saying which it was; it is asked for only while a hold
  key is down. Mouse motion has to be told apart, by what the compositor offers.
  Umbriel: a cursor capture session on the same connection (no frame is captured)
  speaks up in the same batch. Wayfire has no such session: there the pointer
  position is compared.
- **Umbriel.** Everything is a run-time configuration value (`config-set` over
  IPC): nothing is written to a file, and the values outlive a reload. A bind
  reports by entering a submap and leaving it in the same step. Umbriel withholds
  a bound key from the application but still sends the modifier state, which is
  what applications go by for Ctrl+C or AltGr characters (measured: GTK 3 on
  Wayland and X11, Chromium, foot). The window rule list can
  only be replaced as a whole: ours is the user's list plus our rule, made again
  when a `*.toml` in the configuration directory changes (looked at every 5 s,
  never while the card is up; a file included from elsewhere is only seen at the
  next `activate`), and the user's own run-time list, if there was one, is kept in
  the file `rules` beside the records. Umbriel refuses a list that causes any
  warning, also one about a rule of the user: then `hud` is `none` with the setup
  step `umbriel-window-rules`.
- **Wayfire.** Binds belong to the IPC connection, so no records are kept and the
  guard has nothing to remove; a kill gives every key back. A bind always takes
  its key: apps do not see the press of a hold key, only the modifier. For that
  reason a hold key that is no modifier in the user's layout (Compose) is
  refused. The `release` mode of `command/register-binding` is not used for
  modifiers: while such a key is down the `command` plugin runs no other bind, the
  user's included. The release is the modifier change that no bind explains. A key
  that is no modifier changes none, so F8 has a `release` bind beside its ordinary
  one, made after it (Wayfire runs them in that order). During such a hold any
  modifier change is another key, and Escape cancels as one but also reaches the
  application. Wayfire 0.10 calls the client of a `release` bind when the key goes
  up, also when that client is gone: killing this process with F8 down crashed
  0.10.1 within three tries, 0.11.0 not in fifteen. So these keys are offered from
  0.11.0 on (`api-version` 20260726). Of the
  input reports, the first one within 150 ms (a key that was down before, going up;
  a second one is a key that was typed), those a bind or modifier explains,
  those that moved the pointer, and longer runs of them without a move (the mouse
  pushed against an edge) are no other key. Without its plugins Wayfire sets no
  `WAYFIRE_SOCKET`, so `WAYFIRE_CONFIG_FILE` and `XDG_CURRENT_DESKTOP` count as
  well: the setup step could not be shown otherwise.
- **A fault in Wayfire** (0.11.0, still on its main branch 2026-12-23): when the
  `command` plugin is unloaded while an IPC bind exists, the next press of that
  key crashes Wayfire. A note tells the user.
- **niri.** Measured on c8c137d. That is after 26.04, but `Version` still says
  26.04: the `xx_hotkey_manager_v1` global tells. niri has no request to bind a
  key. All processes of the user share
  `$XDG_RUNTIME_DIR/claude-quick-write/niri.kdl`, written from their records
  (`niri/all/<pid>.json`) and included by the user's configuration with
  `optional=true` (without it niri refuses the configuration when the file is
  missing after a reboot). `LoadConfigFile` without a path makes niri read a change
  at once (else within 0.5 s), and the `ConfigLoaded` event says when it is in use:
  5 to 80 ms, more on a busy computer. A binding starts
  `quick-write-signal`, which sends one datagram to every `niri/all/<pid>.sock`,
  with its `NIRI_SOCKET`, so that another niri's keys are ignored; 3 to 5 ms after
  the key. Press and release are two programs and can arrive the wrong way
  round: `Edges` sorts them.
  - Other keys are bound while a modifier hold key is down, by the first symbols
    of the seat's keymap and as numbers (`Ctrl+0x61`): one name niri does not know
    would cost the whole file. That is two reloads per press of such a key. If the
    bindings are not there within 230 ms the hold does not start. A hold of a
    function key or another key that is no modifier does not bind them: niri
    reports its release in any case. Such a hold is only cancelled by a taken key
    (Escape) or another hold key. The app takes Escape while it listens, so with
    any hold key a dictation costs two reloads for that.
  - niri binds symbols, not keys. When another key has the same symbol (Caps Lock
    as a second AltGr, the Neo layout) the hold key is refused.
  - A key the user's configuration binds is refused, never overridden; the files
    are read for that, with everything they include. The keys of niri's window
    switcher count as the user's.
  - If niri refuses the file, it is emptied and niri asked again. Still an error:
    then the user's configuration has one, and the reason says so.
  - Bindings come before shortcuts that apps registered themselves. During a hold
    of Ctrl, Shift or Alt those with the same modifier do not work, and niri
    revokes the ones made with `xx-hotkey-v1` for good (measured). That is why
    `caps.holdKeys.defaults` names F8, F9 and F7 here. An app's own shortcut on a
    hold key, or on a key the card takes (Page Up, Page Down, Ctrl+Return), is
    revoked in the same way.
  - A window rule places the card, because niri does not tell what panels take; its
    bottom centre is remembered for later changes of its size. niri focuses a
    window on a click even where it has no input region: the focus is handed back
    (`hud_took_focus`), the click is lost.
  - Nothing has the focus while the session is locked. That it is locked is seen by
    the locker's process or logind's `LockedHint`.
  - Virtual keyboards run bindings too: Computer Use holding Right Ctrl starts a
    dictation.
  - Not used: niri offers `org.freedesktop.a11y.KeyboardMonitor` to any program. It
    would need no include line and no reload, but it is the screen readers'
    interface and shows every key that is pressed.
- **Which keyboard.** sway's `binding` event does not name the device, so a
  second keyboard's Right Ctrl cannot be told from the first one's: letting go
  of either ends the hold. Hyprland runs our binds the same way, without a
  device.
- **Records.** `$XDG_RUNTIME_DIR/claude-quick-write/<compositor>/<instance>/<pid>.json`
  names what a process may have in the compositor, before it is added and until
  its removal was confirmed. A request without an answer counts as possibly
  carried out: it stays recorded and is retried.
- **Exit.** The process removes at once what takes keys and leaves (normally
  within 20 ms). Its guard (this program again, `--guard-of`) waits for the end
  of a pipe and finishes from the record; the process starts a new one when it
  is gone. If the guard is killed too, a running
  `quick-write` (every 5 s) or the next start gives the keys back.
- **What stays on sway.** The release binds of the hold keys, until sway
  reloads its configuration. sway takes a pointer to a release bind at every
  press of its key, with or without a press bind of ours, and freeing the bind
  before the release crashes sway. They are bound to one keyboard each and run
  before the key goes to applications and input methods, which get press and
  release as always. The file `releases` beside the records lists them for all
  profiles; a mark (a press bind for a keyboard that does not exist) tells
  whether the configuration was reloaded since. If the mark is there and the list
  is not (deleted, damaged), nothing is bound: adding a release bind again would
  replace the old one. `caps` then says `keys: "none"` with the setup step
  `sway-reload`, and a reload puts everything right. A reload
  while a hold key is down crashes sway 1.12 by a fault of its own (any
  `bindsym --release` of the user does the same); a note tells the user. Reloading
  by shortcut is safe, because its last key clears the pointer. Taken keys (Escape, Return, Tab,
  page keys) have no release bind: it would not be tied to a keyboard, and while
  it is there an input method never sees the release of the key. `swallowed`
  therefore reports `down:true` and `down:false` together, at the press.
- **Taken keys during a hold.** The hold key is a modifier itself, so a taken
  Escape would reach the app as Ctrl+Escape. While hold keys are down, and only
  then, the taken keys are also bound with their modifiers (Hyprland: with any).
  Left Ctrl+Escape or Shift+Tab stay the app's. Return with Right Ctrl is
  `ctrl-return` before the hold has begun (if that was asked for) and `return`
  during it.
- **`pause-keys`.** The backend gets no roles and no taken keys, as if the app had
  asked for that; what was asked for stays here and is given to it again at the end.
  Meanwhile `swallow` is only remembered and `recheck` answers with the last
  result.
- **Self-check on Hyprland.** After binding, `hyprctl binds` must list exactly
  one press and one release bind per hold key with our mask and flags. If not,
  everything is removed, `set-keys` refuses the roles, and a `caps` line says
  `keys: "none"` with the reason as the first note. That speaks of the last
  attempt only: `set-keys` without keys clears it, and `set-keys` with keys,
  `recheck` and a reload try again. After three failures in a row `set-keys`
  without keys no longer clears it, so an app that offers its keys again at every
  `caps` line does not run in circles.
- **`caps` event.** Sent when the caps change without a request that answers with
  them: a failed or repaired self-check, a setup step that a reload has done.
  With `keys` (as in the answer to `set-keys`) when the hold keys were bound again
  without a request and the outcome is another one: the user took a key for
  something else, or gave it back.
- **Two profiles with the same key.** Nobody removes a bind another process needs.
  sway and Umbriel: the records say who needs what. niri: the file is written from
  all records. Wayfire: binds belong to the connection (of two processes with the
  same function key the first one gets it, and the other when that one lets go).
  Hyprland: the binds of two processes differ in their modifier mask, except the
  press bind of a key that is no modifier, which has none. With an `hyprland.conf`
  `unbind` takes both, so the other one is added again in the same request. It would
  take a bind of the user in a submap as well, so F8 is refused when there is one
  for `code:74` without modifiers, and an `unbind` that would hit one made later is
  not sent: ours stays, also after the helper has ended, and keeps F8 from all apps
  until the next reload. The helper stops counting its presses, never adds a second
  one, and refuses the key at its next look (a new keyboard, `recheck`). With
  Lua, 0.56 has no code for a `code:` bind, and `remove()` erases every `code:` bind
  with the same modifiers, the user's too: there that bind is only switched off,
  and used again by whoever wants the key next.
- **A key the user takes later.** sway, Hyprland and niri tell of a reload. On
  Umbriel (its answer to `config-get`) and Wayfire (time and size of the
  configuration file) it is looked for every 5 s.
- **A hanging app.** Taken keys go back after 30 s without a `swallow` request.
- **Passive until `activate`.** Before it the process reads versions,
  configuration and the clipboard protocols, no more: no bind, rule, lease,
  record or guard. The backend is created by `activate` and ends with
  `deactivate`; each round has its own guard, and a guard only finishes the
  record that names it. `field` is a guess before `activate` (is the
  accessibility bus installed?): asking the bus could give back a lease a killed
  process left. `doctor` looks the same way.
- **Lock.** Hyprland tells at any time. The others are asked (processes, logind)
  only while Quick write is in use - a hold, taken keys, a card - and until a lock
  that was seen has ended.
- **Last look before a paste** (`wrong_target`). When the virtual keyboard is
  ready and before its first key: the focused window, its field, the lock, and the
  window again, because the application takes the longest to answer. A password
  field, a lock or another window: `pasted:false`, no key. A field that does not
  answer within 250 ms stops nothing. It adds 7 to 8 ms (medians of 20 pastes with
  GTK 3 on all five desktops), 250 ms when the application hangs.
- **Start.** stdin and `--own-pid` are watched from the beginning, and a start
  that takes longer than 4 s ends as `unavailable`. State is never collected
  before it is reported: focus and lock are read when they are written out.
- **Probe.** `own_process`: the window's pid is `--own-pid` and it is not the
  HUD. `ready` needs a positively read focused element and the same focused
  window before and after the read; `takesText` is separate. A selection that
  could not be read, or not all of it (100 000 characters), is `unreadable`: a
  missing `selection` means that nothing is selected. `secure` = password
  field, `terminal` = accessible role terminal. Terminals that are not on the
  accessibility bus (foot, alacritty, kitty) are `unreadable`; the app
  classifies them by `exe` / `bundleId`. While the HUD has focus the answer is
  its owner's identity with `unreadable`.
- `bundleId` is `<process name>:<app id>` (XWayland on sway: `WM_CLASS` instance
  and class). Process name = `/proc/<pid>/comm`, or the executable's name when
  comm is cut at 15 bytes; `exe` = name of `/proc/<pid>/exe`, else comm (KeePassXC
  forbids reading `exe`). `listedId` = full path, absent when unreadable.
- **Window ids.** sway: container id. Umbriel: the first 52 bits of the window's random
  128-bit identifier. Hyprland: `stableId`, a counter that is
  never reused (the window address is).
- Pixels on the wire are physical: logical times the scale of the window's own
  output, given as `scale`.
- **Paste.** The keyboard is created first; then the last look (still that
  window, no password field, not locked, read from stdin less than 2.5 s ago, `PASTE_AGE`), then the
  keys. `pasted: false` means that no key was sent and none will be. Apps go
  by our own keymap; Hyprland looks its binds up by position in the user's
  first layout. Which key is pressed (`src/input/layout.rs`, the same rule in every
  bridge): the key that is V on the active layout. If that layout has no Latin
  letters, the key that is V on the other configured ones, if they agree, or the
  standard V key if none has one. A Latin layout without V: none. On Hyprland
  "active" is always the first configured layout: it looks positions up there,
  whichever is on (measured on 0.57.2: with Dvorak and US, US on, the V of US
  ran a Ctrl+K bind). The active layout is not known (several keyboards on different ones): only if all
  configured layouts lead to the same key. With an input method (fcitx5) the seat
  keeps our own tiny keymap after a paste until the next key press: then the
  layouts read last count, until the configuration is reloaded. A keymap that was
  never readable: no key, except on sway. sway has none to tell after the last
  virtual keyboard has gone, until a key gets as far as an application, and with F8
  as hold key none does. There the standard V key is pressed unless a bind of the
  user goes by position (`bindcode Ctrl+55`, `bindsym --to-code Ctrl+...`): sway
  looks symbols up in the pressing keyboard's own keymap. `pasted: false` says why
  in `reason`.
- **Launchers (Hyprland).** While a layer surface has the keyboard, Hyprland
  still names the last window as active, in its IPC and to the
  foreign-toplevel protocol, and `j/layers` does not say who has the keyboard.
  Known launchers are recognised by namespace; a note covers the others.
- **Clipboard.** The process serves the selection from memory while it owns it.
  A read takes the best plain text, other text formats, KDE's marks (secret, cut
  files) and one image within 1.2 s and says `incomplete` when anything else was
  there or something could not be read. Other names of the same text and other
  encodings of the saved picture (`image/bmp`, `text/ico`) are not "anything
  else". The selection
  ends with the process, as with any Wayland client.
- **Session lock.** Hyprland tells (`j/locked`), and nothing counts as focused
  while it is locked. sway does not: there a running swaylock, gtklock, waylock or
  hyprlock counts, also under its nixpkgs name (`.swaylock-wrapped`; looked for while Quick write is in use, and for `probe` and `paste`). A hold cannot
  start while locked.
- **`--ax-lease`.** cu-atspi's `IsEnabled` lease with this process as holder; the
  guard gives it back after a kill.

## Error contract

- Success: one JSON value on stdout, exit 0.
- Failure: `anyhow` error chain printed to stderr (`{error:#}`), exit 1.
- Unknown/invalid CLI: clap message on stderr, exit 2.

## No-daemon rationale

Unlike `kwin-portal-bridge` (which runs a long-lived `session-start` daemon to
keep a RemoteDesktop/ScreenCast portal grant + PipeWire stream alive), the
wlroots virtual-input and screencopy protocols are **stateless per request** and
need no prior grant. Every subcommand opens a fresh connection, does its work,
and exits. `session-start`/`session-end` are no-ops that report `{ok:true}` to
satisfy the JS session bookkeeping. The single stateful exception is the
`left-mouse-down` holder process described above.

## Explicitly out of scope for v0.1 (matches x11-bridge)

- **`open-app` / `list-installed-apps` / `get-app-icon`** - the JS executor
  resolves and launches `.desktop` entries portably in-process.
- **`read-clipboard` / `write-clipboard`** - the Electron `clipboard` API is
  used directly by the JS in non-Cowork mode; a `wlr-data-control` path is
  deferred.
- **Teach overlays**, **capture-exclusion / set-window-geometry / keep-above** -
  compositor-specific niceties with no portable wlroots path in v0.1.

## Future work

- **Per-window capture on sway.** sway 1.12 advertises the ext protocols and
  the path works behind `WLROOTS_BRIDGE_MASK_CAPTURE=ext`, but it is not the
  default: sway's toplevel capture source returns the whole surface tree
  without a geometry offset (a floating GTK4 dialog's client-side shadow and an
  open combo popup enlarge the buffer, so the window no longer lands on its
  rect) and renders at scale 1, so text on a scaled output is upscaled. On
  that path the buffer is drawn at the client area (`rect` + `window_rect`),
  scaled (nearest neighbour) when its size differs.
- **`ext_image_copy_capture` for whole outputs**: masked keep mode uses it per
  window; plain screenshots and the output cut still use `wlr-screencopy`
  (Sway, Hyprland and Niri all ship it).
- **GNOME-Wayland** is covered by a separate `gnome-portal-bridge` (in
  development), not this binary.
