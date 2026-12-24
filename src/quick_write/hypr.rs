//! Quick write on Hyprland, measured on 0.56.2 and 0.57.2. The text below is
//! about the Lua configuration; [`super::hypr_conf`] has what an
//! `hyprland.conf` (0.56 only) does differently.
//!
//! Everything is added at run time with `eval` and reports through socket2
//! (`custom>>claude-qw-<pid> ...`), so the event names of two processes never
//! mix.
//!
//! **Hold keys.** A press and a release bind per key code, `non_consuming` (the
//! application still gets the key), `dont_inhibit`, `submap_universal`, scoped to
//! the physical keyboards. `ignore_mods` lets the release bind fire (at release
//! the modifier mask still holds the key itself), `transparent` keeps it alive
//! after another key. All four edges of a two-key hold arrive, so the pair is
//! derived here. The release binds also run on a locked session.
//!
//! A hold key that is no modifier (F8) would act in the application at every
//! press, so its press bind consumes. Two things follow. It must not fire for
//! Alt+F8, so it has no `ignore_mods` and carries the empty mask instead of ours;
//! a user's bind with the same mask and key means that the role is refused. And
//! it is `auto_consuming`: 0.57 also withholds every *other* key from the
//! application while the key of a plain consuming bind is down.
//!
//! **Other keys.** One disabled bind per key code and mouse button; the press
//! and release handlers switch them on and off inside the compositor, so there
//! is no round trip and no gap.
//!
//! **Keys without a symbol.** 0.56 with Lua runs every `code:` bind for a key
//! that has no keysym (Fn on some keyboards). One bind for a code that no key
//! sends comes after the hold keys: when it runs, the presses were not real.
//!
//! **Removing binds.** On 0.56 `remove()` also erases every bind with the same modifier
//! mask and key spelling, the user's included. Under `ignore_mods` the mask is
//! not used for matching, so ours carry one nobody binds: all eight modifiers
//! (a second process leaves out one lock-like modifier, see [`tag_mask`]).
//! Swallow binds need their real modifiers, so they are told apart by an odd
//! spelling of the key name (`eSCAPE`), which Hyprland resolves like the usual
//! one. For the press bind of F8 there is neither: see [`lua_drop_press`], and
//! [`conf::unbind`] for an `hyprland.conf`. An object that has already expired is never touched: on 0.55 / 0.56
//! `remove()` on it crashes the compositor.
//!
//! **HUD.** Two window rules for the HUD's class and title. Hyprland cannot
//! remove a rule; ours are disabled on exit and used again by the next start.
//! While the `no_focus` rule is on, clicks pass through the HUD as well; a
//! pointer that already rests on it has to be moved to where it is first. With
//! it off, `no_follow_mouse` keeps the keyboard with the application until the
//! card is clicked.
//!
//! `eval` clears the list of configuration errors Hyprland shows until the
//! next reload; there is no other run-time interface.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::backend::{Backend, HudMatch, KeyReport, Raw, RawSink, Refresh, Win, Windows};
use super::hold::{Combo, HoldKey, KeyEvent, MAX_HOLD, Modifier, Roles};
use super::hypr_conf::{self as conf, Part};
use super::proto::{Caps, HoldKeys, Refused, SwallowKey};
use super::records::{self, Records};
use super::sway::canonical_key;
use crate::abort::hypr::cmd::{EXPIRED, is_ok, lua_str};
use crate::abort::hypr::{self as ipc, Dialect, Paths};
use crate::output::Rect;

/// Lua global with the objects of every process (`p`) and the rules (`r`).
const TABLE: &str = "__claude_qw";
/// Prefix of our event names and bind descriptions.
const MARKER: &str = "claude-qw-";
/// Description of a press bind that takes its key (Lua): it can outlive the
/// process, see [`lua_drop_press`].
const PRESS_NAME: &str = "claude-qw-key";
/// A key code no keyboard sends (evdev has no key 0).
const NO_KEY: u8 = 8;
/// Layer surfaces of programs that take the keyboard while they are shown.
/// Hyprland goes on naming the last window as the active one, and tells of no
/// layer surface whether it has the keyboard.
const LAUNCHERS: [&str; 6] = ["launcher", "rofi", "wofi", "walker", "anyrun", "menu"];
/// Failed self-checks in a row until only a reload, `recheck` or a check that
/// succeeds changes [`Hyprland::broken`].
const BROKEN_TRIES: u32 = 3;
/// How often the keyboards are compared (Hyprland reports no hot-plug).
const DEVICE_POLL: Duration = Duration::from_secs(2);
/// How often records of killed processes are looked for.
const CLEAN_EVERY: Duration = Duration::from_secs(5);
/// Processes that can run side by side: `Tab` has this many odd spellings.
const SLOTS: usize = 5;

// --------------------------------------------------------------- Lua text

/// Hyprland's modifier names by bit.
pub const MODS: [&str; 8] = [
    "SHIFT", "CAPS", "CTRL", "ALT", "MOD2", "MOD3", "SUPER", "MOD5",
];

/// Modifiers of a bind that must never share its mask with a user's bind: all,
/// or all but a lock-like one.
pub fn tag_bits(slot: usize) -> u32 {
    const LEFT_OUT: [u32; SLOTS] = [0, 1 << 1, 1 << 4, 1 << 5, 1 << 7];
    255 & !LEFT_OUT[slot % SLOTS]
}

/// Like [`tag_bits`], for a second bind of the same key code.
pub fn other_bits(slot: usize) -> u32 {
    tag_bits(slot) & !1
}

pub fn tag_mask(slot: usize) -> String {
    mask_text(tag_bits(slot))
}

fn mask_text(bits: u32) -> String {
    MODS.iter()
        .enumerate()
        .filter(|(i, _)| bits >> i & 1 == 1)
        .map(|(_, m)| format!("{m} + "))
        .collect()
}

/// The `slot`-th spelling of `name` that nobody writes: not all lower, all
/// upper or capitalized, and not the one `abort-watch` uses.
pub fn odd_spelling(name: &str, slot: usize) -> String {
    let lower = name.to_ascii_lowercase();
    let upper = name.to_ascii_uppercase();
    let title = format!("{}{}", &upper[..1], &lower[1..]);
    (0u32..1 << name.len())
        .map(|bits| {
            lower
                .chars()
                .enumerate()
                .map(|(i, c)| {
                    if bits >> i & 1 == 1 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .filter(|s| *s != lower && *s != upper && *s != title && s != ipc::cmd::KEY)
        .nth(slot % SLOTS)
        .unwrap_or(title)
}

/// Key name without modifiers, and whether Ctrl belongs to it.
pub fn swallow_key(key: SwallowKey) -> (&'static str, bool) {
    match key {
        SwallowKey::Escape => ("Escape", false),
        SwallowKey::Return => ("Return", false),
        SwallowKey::CtrlReturn => ("Return", true),
        SwallowKey::Tab => ("Tab", false),
        SwallowKey::PageUp => ("Prior", false),
        SwallowKey::PageDown => ("Next", false),
    }
}

pub const SWALLOW_KEYS: [SwallowKey; 6] = [
    SwallowKey::Escape,
    SwallowKey::Return,
    SwallowKey::CtrlReturn,
    SwallowKey::Tab,
    SwallowKey::PageUp,
    SwallowKey::PageDown,
];

/// Everything that names one process in the compositor.
#[derive(Debug, Clone)]
pub struct Names {
    pub pid: u32,
    pub slot: usize,
}

impl Names {
    pub fn marker(&self) -> String {
        format!("{MARKER}{}", self.pid)
    }

    /// `P`: this process's table, created when missing.
    fn table(&self) -> String {
        format!(
            "local G = {TABLE} or {{p = {{}}, r = {{}}}}\n{TABLE} = G\nlocal P = G.p[{0}] or {{}}\nG.p[{0}] = P\n",
            lua_str(&self.pid.to_string())
        )
    }
}

/// `drop_binds(list)`: remove the binds of a list that still exist.
fn lua_drop() -> String {
    format!(
        "local function drop_binds(l) for _, b in ipairs(l or {{}}) do if tostring(b) ~= {} then pcall(function() b:remove() end) end end end\n",
        lua_str(EXPIRED)
    )
}

/// Remove every bind of process `pid`.
fn lua_remove_process(pid: u32) -> String {
    let id = lua_str(&pid.to_string());
    format!(
        "eval local G = {TABLE}\nif G and G.p[{id}] then local P = G.p[{id}]\n{}{}drop_press(); drop_binds(P.hold); drop_binds(P.stray); drop_binds(P.down); drop_binds(P.up); drop_binds(P.held); G.p[{id}] = nil end",
        lua_drop(),
        lua_drop_press(),
    )
}

/// `drop_press()`: give back the keys of `P.press`. 0.56 forgets the code of a
/// `code:` bind, and `remove()` erases every such bind with the same modifiers,
/// here none: another process's and the user's own. So there these binds are only
/// switched off, and `G.spare` keeps them for whoever wants the key next.
fn lua_drop_press() -> String {
    format!(
        "G.spare = G.spare or {{}}
local function drop_press() local keep = tostring(hl.version and hl.version()):find(\"^v?0%.56\") ~= nil
for _, e in pairs(P.press or {{}}) do e.run = nil
if not keep then drop_binds({{e.bind}}) elseif tostring(e.bind) ~= {} then e.bind:set_enabled(false); G.spare[#G.spare + 1] = e end end
P.press = {{}} end
",
        lua_str(EXPIRED)
    )
}

/// Remove the hold binds and the binds for the other keys of this process.
fn lua_no_holds(n: &Names) -> String {
    format!(
        "eval {}{}{}drop_press(); drop_binds(P.hold); drop_binds(P.stray); P.hold = {{}}; P.stray = {{}}",
        lua_drop(),
        n.table(),
        lua_drop_press(),
    )
}

/// `, device = {...}`; empty for the test-only unscoped form.
fn lua_devices(devices: Option<&BTreeSet<String>>) -> String {
    devices.map_or_else(String::new, |d| {
        let list: Vec<String> = d.iter().map(|n| lua_str(n)).collect();
        format!(
            ", device = {{inclusive = true, list = {{{}}}}}",
            list.join(", ")
        )
    })
}

/// Bind `keys` as hold keys and every other key and mouse button as stray,
/// replacing what this process had.
fn lua_hold(n: &Names, keys: &BTreeSet<HoldKey>, devices: Option<&BTreeSet<String>>) -> String {
    let marker = n.marker();
    let desc = lua_str(&marker);
    let dev = lua_devices(devices);
    let mask = tag_mask(n.slot);
    let shared_flags = "dont_inhibit = true, transparent = true, submap_universal = true";
    let base = format!("{shared_flags}, description = {desc}");
    let press_base = format!("{shared_flags}, description = {}", lua_str(PRESS_NAME));
    let common = format!("non_consuming = true, ignore_mods = true, {base}");
    let codes = |taken: bool| -> String {
        let all = keys.iter().filter(|k| k.is_modifier() != taken);
        let all: Vec<String> = all.map(|k| k.code().to_string()).collect();
        all.join(", ")
    };
    format!(
        "eval {drop}{table}{drop_press}drop_press(); drop_binds(P.hold); drop_binds(P.stray); P.hold = {{}}; P.stray = {{}}; P.other = {{}}
local function stray(on, me) P.on = on; for _, b in ipairs(P.stray) do if tostring(b) ~= {expired} then b:set_enabled(on) end end
for c, b in pairs(P.other) do if tostring(b) ~= {expired} then b:set_enabled(on and c ~= me) end end
for i, b in ipairs(P.held or {{}}) do if tostring(b) ~= {expired} then b:set_enabled(on and (P.want or {{}})[i] == true) end end end
local mine = {{}}
local function up(c) P.hold[#P.hold + 1] = hl.bind({mask} .. \"code:\" .. c, function() hl.dispatch(hl.dsp.event({ev_up} .. c)); stray(false) end, {{release = true, locked = true, {common}{dev}}}) end
for _, c in ipairs({{{shared}}}) do mine[c] = true
P.hold[#P.hold + 1] = hl.bind({mask} .. \"code:\" .. c, function() hl.dispatch(hl.dsp.event({ev_down} .. c)); stray(true) end, {{{common}{dev}}})
up(c) end
local function press(c) local e; local on = c .. {on}
for i, s in ipairs(G.spare) do if s.on == on and tostring(s.bind) ~= {expired} then e = table.remove(G.spare, i); break end end
if not e then e = {{on = on}}; e.bind = hl.bind(\"code:\" .. c, function() if e.run then e.run() end end, {{auto_consuming = true, {press_base}{dev}}}) end
e.run = function() hl.dispatch(hl.dsp.event({ev_down} .. c)); stray(true, c) end; e.bind:set_enabled(true); P.press[c] = e end
for _, c in ipairs({{{taken}}}) do mine[c] = true
press(c)
up(c)
P.other[c] = hl.bind({other} .. \"code:\" .. c, hl.dsp.event({ev_stray}), {{{common}{dev}}})
P.hold[#P.hold + 1] = P.other[c] end
P.hold[#P.hold + 1] = hl.bind({mask} .. \"code:{NO_KEY}\", hl.dsp.event({ev_none}), {{{common}{dev}}})
for c = 9, 255 do if not mine[c] then P.stray[#P.stray + 1] = hl.bind({mask} .. \"code:\" .. c, hl.dsp.event({ev_stray}), {{{common}{dev}}}) end end
for m = 272, 276 do P.stray[#P.stray + 1] = hl.bind({mask} .. \"mouse:\" .. m, hl.dsp.event({ev_stray}), {{{common}}}) end
stray(false)",
        drop = lua_drop(),
        drop_press = lua_drop_press(),
        on = lua_str(&dev),
        press_base = press_base,
        table = n.table(),
        expired = lua_str(EXPIRED),
        shared = codes(false),
        taken = codes(true),
        mask = lua_str(&mask),
        other = lua_str(&mask_text(other_bits(n.slot))),
        ev_down = lua_str(&format!("{marker} down ")),
        ev_up = lua_str(&format!("{marker} up ")),
        ev_none = lua_str(&format!("{marker} none")),
        ev_stray = lua_str(&format!("{marker} stray")),
    )
}

/// Create the swallow binds of this process, all disabled. The release binds
/// ignore modifiers (Ctrl may go up before Return) and let the key through:
/// the application gets the release of a press it saw, and none of a press
/// that was taken. `P.held`: the same keys with whatever modifiers, on only while
/// a hold key is down (which is a modifier itself).
fn lua_swallow_create(n: &Names) -> String {
    let marker = n.marker();
    let desc = lua_str(&marker);
    let base = format!("dont_inhibit = true, submap_universal = true, description = {desc}");
    let mut out = format!(
        "eval {}{}drop_binds(P.down); drop_binds(P.up); drop_binds(P.held); P.down = {{}}; P.up = {{}}; P.held = {{}}\n",
        lua_drop(),
        n.table()
    );
    let mut names = BTreeSet::new();
    for (i, key) in SWALLOW_KEYS.into_iter().enumerate() {
        let (name, ctrl) = swallow_key(key);
        names.insert(name);
        out.push_str(&format!(
            "P.down[{}] = hl.bind({}, hl.dsp.event({}), {{{base}}})\n",
            i + 1,
            lua_str(&format!(
                "{}{}",
                if ctrl { "CTRL + " } else { "" },
                odd_spelling(name, n.slot)
            )),
            lua_str(&format!("{marker} sd {}", key.vk())),
        ));
    }
    for (i, name) in names.into_iter().enumerate() {
        out.push_str(&format!(
            "P.up[{}] = hl.bind({}, hl.dsp.event({}), {{release = true, non_consuming = true, transparent = true, ignore_mods = true, {base}}})\n",
            i + 1,
            lua_str(&format!("{}{name}", tag_mask(n.slot))),
            lua_str(&format!("{marker} su {name}")),
        ));
        out.push_str(&format!(
            "P.held[{}] = hl.bind({}, hl.dsp.event({}), {{ignore_mods = true, {base}}})\n",
            i + 1,
            lua_str(&format!(
                "{}{}",
                tag_mask(n.slot),
                odd_spelling(name, n.slot)
            )),
            lua_str(&format!("{marker} sh {name}")),
        ));
    }
    out.push_str(
        "for _, l in ipairs({P.down, P.up, P.held}) do for _, b in ipairs(l) do b:set_enabled(false) end end",
    );
    out
}

/// The keys of `keys` that are also taken with the modifiers of a hold, by name.
/// Ctrl+Return is a key of its own.
pub fn held_names(keys: &BTreeSet<SwallowKey>) -> BTreeSet<&'static str> {
    keys.iter()
        .map(|k| swallow_key(*k))
        .filter(|(_, ctrl)| !ctrl)
        .map(|(name, _)| name)
        .collect()
}

/// Take exactly `keys`; `release`: report releases. Fails when a bind is gone.
fn lua_swallow(n: &Names, keys: &BTreeSet<SwallowKey>, release: bool) -> String {
    let on: Vec<&str> = SWALLOW_KEYS
        .iter()
        .map(|k| if keys.contains(k) { "true" } else { "false" })
        .collect();
    let held = held_names(keys);
    let all = held_names(&SWALLOW_KEYS.into_iter().collect());
    let want: Vec<&str> = all
        .iter()
        .map(|n| if held.contains(n) { "true" } else { "false" })
        .collect();
    format!(
        "eval {}local on = {{{}}}\nP.want = {{{}}}\nfor i, b in ipairs(P.down) do if tostring(b) == {e} then error(\"bind is gone\") end b:set_enabled(on[i]) end\nfor _, b in ipairs(P.up) do if tostring(b) ~= {e} then b:set_enabled({release}) end end\nfor i, b in ipairs(P.held) do if tostring(b) ~= {e} then b:set_enabled(P.on == true and P.want[i]) end end",
        n.table(),
        on.join(", "),
        want.join(", "),
        e = lua_str(EXPIRED),
    )
}

/// Key of the HUD's rules in [`TABLE`]: they outlive a process.
fn rule_key(hud: &HudMatch) -> String {
    lua_str(&format!("{}|{}", hud.app_id, hud.title))
}

/// Create the HUD's rules once and switch them on.
fn lua_rules(n: &Names, hud: &HudMatch) -> String {
    let matching = format!(
        "match = {{class = {}, title = {}}}",
        lua_str(&hud.app_id_regex()),
        lua_str(&hud.title_regex())
    );
    // A rule with the same name would take this one over.
    let name = |s: &str| {
        lua_str(&format!(
            "claude-quick-write{s} {} {}",
            hud.app_id, hud.title
        ))
    };
    format!(
        "eval {table}local K = {key}
if not G.r[K] then G.r[K] = {{
hl.window_rule({{name = {n1}, {matching}, float = true, pin = true, no_initial_focus = true, no_follow_mouse = true, border_size = 0, rounding = 0, no_shadow = true, no_blur = true, no_dim = true, no_anim = true, opacity = \"1.0 override 1.0 override\", move = \"(monitor_w-window_w)/2 monitor_h-window_h\"}}),
hl.window_rule({{name = {n2}, {matching}, no_focus = true}}) }} end
for _, r in ipairs(G.r[K]) do r:set_enabled(true) end",
        table = n.table(),
        key = rule_key(hud),
        n1 = name(""),
        n2 = name("-passive"),
    )
}

/// Switch rule `index` (1: placement, 2: `no_focus`) or all of them.
fn lua_rule_enabled(hud: &HudMatch, index: Option<u8>, on: bool) -> String {
    let which = index.map_or_else(|| "true".to_owned(), |i| format!("i == {i}"));
    format!(
        "eval local G = {TABLE}\nif G and G.r[{}] then for i, r in ipairs(G.r[{0}]) do if {which} then r:set_enabled({on}) end end end",
        rule_key(hud)
    )
}

/// Make Hyprland look again at what is under the pointer: when `no_focus` comes
/// back on, a pointer that rests on the HUD would still click it (0.57). Moving
/// it to where it is does that. The window below may take the focus from it, so
/// that is put back.
const LUA_LOOK_AGAIN: &str = "eval local w, p = hl.get_active_window(), hl.get_cursor_pos()
if p then hl.dispatch(hl.dsp.cursor.move({x = p.x, y = p.y}))
local n = hl.get_active_window()
if w and n and n.address ~= w.address then hl.dispatch(hl.dsp.focus({window = \"address:\" .. w.address})) end end";

// ------------------------------------------------------------------ events

/// Socket2 lines to raw events. Remembers which keys are down: the pair of a
/// two-key hold and the key behind a swallowed release come from that.
#[derive(Debug, Default)]
struct Reader {
    /// The keys that are bound. A press bind can outlive that (see
    /// [`conf::unbind`]), and its release bind does not.
    bound: BTreeSet<HoldKey>,
    down: Vec<HoldKey>,
    /// When the last of them went down.
    since: Option<Instant>,
    taken: HashMap<&'static str, SwallowKey>,
}

impl Reader {
    /// Are hold keys down? No longer than a hold can last: a release can get
    /// lost.
    fn is_held(&mut self) -> bool {
        if self.since.is_none_or(|t| t.elapsed() > MAX_HOLD) {
            self.down.clear();
        }
        !self.down.is_empty()
    }

    fn line(&mut self, marker: &str, line: &str) -> Vec<Raw> {
        if let Some(rest) = line.strip_prefix("custom>>") {
            return rest
                .strip_prefix(marker)
                .and_then(|r| r.strip_prefix(' '))
                .and_then(|r| self.ours(r))
                .into_iter()
                .collect();
        }
        let Some((event, _)) = line.split_once(">>") else {
            return Vec::new();
        };
        match event {
            "configreloaded" => {
                *self = Self::default();
                vec![Raw::Refresh(Refresh::Reload), Raw::Focus]
            }
            "openwindow" => vec![Raw::Mapped, Raw::Focus],
            "activewindowv2" | "closewindow" | "workspacev2" | "focusedmonv2"
            | "activespecialv2" => vec![Raw::Focus],
            _ => Vec::new(),
        }
    }

    fn ours(&mut self, rest: &str) -> Option<Raw> {
        if rest == "stray" {
            return Some(Raw::Key(KeyEvent::Stray));
        }
        if rest == "none" {
            // Not the hold keys: one key without a symbol (see [`NO_KEY`]).
            self.down.clear();
            return Some(Raw::Key(KeyEvent::Stray));
        }
        let (kind, arg) = rest.split_once(' ')?;
        match kind {
            "down" => {
                let key = HoldKey::from_code(arg.parse().ok()?)?;
                if !self.bound.contains(&key) {
                    return None;
                }
                if self.is_held() && self.down.contains(&key) {
                    // It cannot go down twice: a key without a symbol, which
                    // 0.56 with Lua takes for every hold key.
                    return Some(Raw::Key(KeyEvent::Stray));
                }
                let with = self.down.last().copied();
                self.down.push(key);
                self.since = Some(Instant::now());
                Some(Raw::Key(KeyEvent::Press { key, with }))
            }
            "up" => {
                let key = HoldKey::from_code(arg.parse().ok()?)?;
                self.down.retain(|k| *k != key);
                Some(Raw::Key(KeyEvent::Release))
            }
            "sd" => {
                let key = SWALLOW_KEYS.into_iter().find(|k| k.vk() == arg)?;
                self.taken.insert(swallow_key(key).0, key);
                Some(Raw::Swallowed(key, true))
            }
            // With a hold key down.
            "sh" => {
                let name = SWALLOW_KEYS.map(|k| swallow_key(k).0);
                let name = name.into_iter().find(|n| *n == arg)?;
                // The bind without modifiers ran too (Right Alt can be none).
                if self.taken.contains_key(name) {
                    return None;
                }
                let ctrl = matches!(self.down[..], [k] if k.modifier() == Some(Modifier::Control));
                let key = SWALLOW_KEYS
                    .into_iter()
                    .filter(|k| swallow_key(*k).0 == name)
                    .find(|k| swallow_key(*k).1 == (ctrl && name == "Return"))?;
                self.taken.insert(name, key);
                Some(Raw::Swallowed(key, true))
            }
            // The release of a press that was not taken means nothing.
            "su" => Some(Raw::Swallowed(self.taken.remove(arg)?, false)),
            _ => None,
        }
    }
}

// ----------------------------------------------------------------- windows

fn num(v: &Value, k: &str) -> Option<i32> {
    v.get(k).and_then(Value::as_i64)?.try_into().ok()
}

/// `stableId` (hexadecimal text): a number Hyprland never gives out twice,
/// unlike the window's address, which is a reused heap pointer.
fn window_id(client: &Value) -> Option<u64> {
    let hex = client.get("stableId").and_then(Value::as_str)?;
    u64::from_str_radix(hex, 16)
        .ok()
        .filter(|id| (1..1 << 53).contains(id))
}

struct Monitor {
    id: i64,
    scale: f64,
    rect: Rect,
    /// Without the space bars reserve.
    area: Rect,
}

fn parse_monitors(v: &Value) -> Vec<Monitor> {
    let one = |m: &Value| {
        let scale = m
            .get("scale")
            .and_then(Value::as_f64)
            .filter(|s| *s > 0.0)?;
        let logical = |k| Some((f64::from(num(m, k)?) / scale).round() as i32);
        let (mut width, mut height) = (logical("width")?, logical("height")?);
        // The mode is given in the panel's own orientation.
        if num(m, "transform").unwrap_or(0) % 2 != 0 {
            (width, height) = (height, width);
        }
        let rect = Rect {
            x: num(m, "x")?,
            y: num(m, "y")?,
            width,
            height,
        };
        let r = |i: usize| -> i32 {
            m.pointer(&format!("/reserved/{i}"))
                .and_then(Value::as_i64)
                .and_then(|n| n.try_into().ok())
                .unwrap_or(0)
        };
        Some(Monitor {
            id: m.get("id")?.as_i64()?,
            scale,
            rect,
            area: Rect {
                x: rect.x + r(0),
                y: rect.y + r(1),
                width: width - r(0) - r(2),
                height: height - r(1) - r(3),
            },
        })
    };
    v.as_array().into_iter().flatten().filter_map(one).collect()
}

/// Windows with their addresses.
fn parse_clients(clients: &Value, monitors: &[Monitor]) -> Vec<(String, Win)> {
    let one = |c: &Value| {
        if c.get("mapped").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let text = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or_default();
        let at = |k: &str, i: usize| -> Option<i32> { c.get(k)?.get(i)?.as_i64()?.try_into().ok() };
        let rect = (|| {
            Some(Rect {
                x: at("at", 0)?,
                y: at("at", 1)?,
                width: at("size", 0).filter(|w| *w > 0)?,
                height: at("size", 1).filter(|h| *h > 0)?,
            })
        })();
        let on = c
            .get("monitor")
            .and_then(Value::as_i64)
            .and_then(|id| monitors.iter().find(|m| m.id == id));
        Some((
            text("address").to_owned(),
            Win {
                id: window_id(c)?,
                pid: c
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok())
                    .filter(|p| *p > 0),
                app_id: text("class").to_owned(),
                instance: None,
                title: text("title").to_owned(),
                rect,
                // Borders are not part of `at` / `size`.
                content: rect,
                scale: on.map_or(1.0, |m| m.scale),
                workarea: on.map(|m| m.area),
            },
        ))
    };
    clients
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(one)
        .collect()
}

#[derive(Clone)]
struct HyprWindows {
    sock: PathBuf,
    /// An `hyprland.conf`: dispatchers have their old names.
    conf: bool,
}

impl HyprWindows {
    fn clients(&self) -> Result<Vec<(String, Win)>> {
        let monitors = parse_monitors(&ipc::json(&self.sock, "monitors")?);
        let clients = ipc::json(&self.sock, "clients")?;
        if !clients.is_array() {
            bail!("unexpected Hyprland clients reply");
        }
        Ok(parse_clients(&clients, &monitors))
    }

    fn active_address(&self) -> Result<Option<String>> {
        let active = ipc::json(&self.sock, "activewindow")?;
        Ok(active
            .get("address")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn focus_address(&self, address: &str) -> Result<()> {
        let window = format!("address:{address}");
        let req = if self.conf {
            format!("dispatch focuswindow {window}")
        } else {
            format!("dispatch hl.dsp.focus({{window = {}}})", lua_str(&window))
        };
        send(&self.sock, &req)
    }

    fn place(&self, id: u64, x: i32, y: i32) -> Result<()> {
        let window = format!("address:{}", self.address(id)?);
        let req = if self.conf {
            format!("dispatch movewindowpixel exact {x} {y},{window}")
        } else {
            let window = lua_str(&window);
            format!("dispatch hl.dsp.window.move({{x = {x}, y = {y}, window = {window}}})")
        };
        send(&self.sock, &req)
    }

    /// See [`LUA_LOOK_AGAIN`].
    fn look_again(&self) -> Result<()> {
        if !self.conf {
            return send(&self.sock, LUA_LOOK_AGAIN);
        }
        let before = self.active_address()?;
        let p = ipc::json(&self.sock, "cursorpos")?;
        if let (Some(x), Some(y)) = (num(&p, "x"), num(&p, "y")) {
            send(&self.sock, &format!("dispatch movecursor {x} {y}"))?;
        }
        match before {
            Some(a) if self.active_address()?.as_ref() != Some(&a) => self.focus_address(&a),
            _ => Ok(()),
        }
    }

    fn address(&self, id: u64) -> Result<String> {
        self.clients()?
            .into_iter()
            .find(|(_, w)| w.id == id)
            .map(|(a, _)| a)
            .filter(|a| a.starts_with("0x"))
            .ok_or_else(|| anyhow!("no window {id}"))
    }
}

fn is_locked(sock: &Path) -> Option<bool> {
    ipc::json(sock, "locked").ok()?.get("locked")?.as_bool()
}

/// Is one of [`LAUNCHERS`] on the screen (`j/layers`)?
fn launcher_open(layers: &Value) -> bool {
    let levels = |m: &Value| m.get("levels").and_then(Value::as_object).cloned();
    layers
        .as_object()
        .into_iter()
        .flat_map(|m| m.values().filter_map(levels))
        .flat_map(|l| l.into_iter().map(|(_, v)| v))
        .filter_map(|v| v.as_array().cloned())
        .flatten()
        .any(|l| {
            let name = l.get("namespace").and_then(Value::as_str);
            name.is_some_and(|n| LAUNCHERS.contains(&n)) && num(&l, "w").is_some_and(|w| w > 0)
        })
}

impl Windows for HyprWindows {
    /// Nothing has the keyboard while the session is locked, also when that
    /// cannot be told, nor under a launcher.
    fn focused(&self) -> Result<Option<Win>> {
        if is_locked(&self.sock) != Some(false) || launcher_open(&ipc::json(&self.sock, "layers")?)
        {
            return Ok(None);
        }
        let Some(address) = self.active_address()? else {
            return Ok(None);
        };
        Ok(self
            .clients()?
            .into_iter()
            .find(|(a, _)| *a == address)
            .map(|(_, w)| w))
    }

    fn list(&self) -> Result<Vec<Win>> {
        Ok(self.clients()?.into_iter().map(|(_, w)| w).collect())
    }

    fn focus(&self, id: u64) -> Result<()> {
        self.focus_address(&self.address(id)?)
    }

    fn locked(&self) -> Option<bool> {
        is_locked(&self.sock)
    }

    /// Hyprland looks up its binds in the first layout, whichever is on.
    fn position_layout(&self) -> Option<usize> {
        Some(0)
    }

    fn pointer_area(&self) -> Option<(Rect, f64)> {
        let p = ipc::json(&self.sock, "cursorpos").ok()?;
        let (x, y) = (num(&p, "x")?, num(&p, "y")?);
        parse_monitors(&ipc::json(&self.sock, "monitors").ok()?)
            .into_iter()
            .find(|m| {
                let r = m.rect;
                (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)
            })
            .map(|m| (m.area, m.scale))
    }
}

pub fn windows(sock: &Path, conf: bool) -> Arc<dyn Windows> {
    Arc::new(HyprWindows {
        sock: sock.to_owned(),
        conf,
    })
}

/// A request whose only good answer is `ok`.
fn send(sock: &Path, req: &str) -> Result<()> {
    let reply = ipc::raw(sock, req)?;
    if is_ok(&reply) {
        Ok(())
    } else {
        // The first line names the problem; the rest is a Lua traceback.
        let line = reply.trim().lines().next().unwrap_or("no answer");
        bail!("Hyprland: {line:.200}")
    }
}

/// Several `keyword` commands.
fn send_all(sock: &Path, cmds: &[String]) -> Result<()> {
    for req in conf::batches(cmds) {
        if let Some(e) = conf::batch_error(&ipc::raw(sock, &req)?) {
            bail!("Hyprland: {e:.200}");
        }
    }
    Ok(())
}

fn listed(sock: &Path) -> Result<Vec<UserBind>> {
    // Without any bind the answer is empty: something that always answers
    // comes after it.
    let text = ipc::raw(sock, "[[BATCH]]binds;j/locked")?;
    match text.rsplit_once("\"locked\"") {
        Some((binds, _)) => Ok(parse_binds(binds)),
        None => bail!("no answer from Hyprland"),
    }
}

/// The other running processes, whose keys are to stay.
fn others_of(all: Vec<records::Entry<Data>>, pid: u32) -> Vec<conf::Other> {
    all.into_iter()
        .filter(|e| e.alive && e.pid != pid)
        .map(|e| conf::Other {
            names: Names {
                pid: e.pid,
                slot: e.data.slot,
            },
            devices: (!e.data.every_keyboard).then_some(e.data.devices),
        })
        .collect()
}

/// Remove every bind of process `pid`. Call with the lock of `records` held.
fn remove_process(sock: &Path, is_conf: bool, records: &Records, pid: u32) -> Result<()> {
    if !is_conf {
        return send(sock, &lua_remove_process(pid));
    }
    let marker = Names { pid, slot: 0 }.marker();
    let others = others_of(records.all(), pid);
    let binds = listed(sock)?;
    send_all(sock, &conf::unbind(&binds, &marker, Part::All, &others))?;
    if !conf::unbind(&listed(sock)?, &marker, Part::All, &[]).is_empty() {
        bail!("Hyprland still has keys of Quick write");
    }
    Ok(())
}

fn rules_off(sock: &Path, is_conf: bool, hud: &HudMatch) -> Result<()> {
    if !is_conf {
        return send(sock, &lua_rule_enabled(hud, None, false));
    }
    send_all(
        sock,
        &[false, true].map(|passive| conf::rule_enabled(hud, passive, false)),
    )
}

// ---------------------------------------------------- the user's own binds

/// One bind of the plain-text `binds` reply (the JSON reply leaves out `code:`
/// keys). 0.56 shows neither `ignore_mods` nor `submap_universal`: there a user
/// bind that relies on them to collide with ours is not noticed.
#[derive(Debug, Default, PartialEq)]
pub struct UserBind {
    release: bool,
    /// Flags: letters (0.56) or names (0.57).
    flags: BTreeSet<String>,
    /// Fires with any modifiers (0.57).
    ignore_mods: bool,
    /// Fires inside every submap (0.57).
    universal: bool,
    pub mask: u32,
    submap: String,
    pub key: String,
    pub description: String,
}

impl UserBind {
    pub fn is_ours(&self) -> bool {
        self.description.starts_with(MARKER)
    }

    /// What users call it.
    fn shown(&self) -> String {
        let what = if self.description.is_empty() {
            self.key.clone()
        } else {
            format!("\"{}\"", self.description)
        };
        if self.submap.is_empty() {
            what
        } else {
            format!("{what} in the submap \"{}\"", self.submap)
        }
    }
}

pub fn parse_binds(text: &str) -> Vec<UserBind> {
    let mut out: Vec<UserBind> = Vec::new();
    for line in text.lines() {
        if let Some(flags) = line.strip_prefix("bind") {
            // 0.56: one letter per flag, right after the word.
            out.push(UserBind {
                release: flags.contains('r'),
                flags: flags.trim().chars().map(String::from).collect(),
                ..Default::default()
            });
            continue;
        }
        let (Some(b), Some((k, v))) = (out.last_mut(), line.trim().split_once(':')) else {
            continue;
        };
        let v = v.trim();
        match k {
            // 0.57: a list of names.
            "flags" => {
                b.flags = v.split(',').map(|f| f.trim().to_owned()).collect();
                let has = |name: &str| b.flags.contains(name);
                (b.release, b.ignore_mods, b.universal) =
                    (has("release"), has("ignore_mods"), has("submap_universal"));
            }
            "modmask" => b.mask = v.parse().unwrap_or(0),
            "submap" => v.clone_into(&mut b.submap),
            // A `code:` key is listed with its modifiers in front.
            "key" => {
                let last = v.rsplit('+').next().map_or("", str::trim);
                b.key = if last.is_empty() { v } else { last }.to_owned();
            }
            // With an `hyprland.conf` a `code:` key is only here.
            "keycode" if b.key.is_empty() && v != "0" => b.key = format!("code:{v}"),
            "description" => v.clone_into(&mut b.description),
            _ => {}
        }
    }
    out
}

/// Are exactly the hold binds of process `n` there, as they were asked for? A
/// Hyprland that takes them another way must not be used: a press without its
/// release is a microphone that stays open.
fn check_holds(
    binds: &[UserBind],
    n: &Names,
    keys: &BTreeSet<HoldKey>,
    is_conf: bool,
    scoped: bool,
) -> Result<()> {
    let marker = n.marker();
    // Code, release, and whether applications do not get it.
    let mut want: Vec<(String, bool, bool)> = keys
        .iter()
        .flat_map(|k| {
            [false, true].map(|up| (format!("code:{}", k.code()), up, !up && !k.is_modifier()))
        })
        .collect();
    if !is_conf {
        want.push((format!("code:{NO_KEY}"), false, false));
    }
    for (key, release, taken) in want {
        let name = if taken && !is_conf {
            PRESS_NAME
        } else {
            &marker
        };
        let hits: Vec<&UserBind> = binds
            .iter()
            .filter(|b| b.description == name && b.key == key && b.release == release)
            .filter(|b| b.mask != other_bits(n.slot))
            .collect();
        // Several processes can have a press bind of that name, all alike.
        let b = match hits[..] {
            [b] => b,
            [b, ..] if name == PRESS_NAME => b,
            _ => bail!("Hyprland accepted the key bindings but does not list them"),
        };
        let named = b.flags.iter().any(|f| f.len() > 1);
        let mut flags = if taken {
            let named_ones = [
                "auto_consuming",
                "transparent",
                "submap_universal",
                "dont_inhibit",
            ];
            named_ones[..if named { 4 } else { 0 }].to_vec()
        } else if named {
            vec![
                "non_consuming",
                "ignore_mods",
                "transparent",
                "submap_universal",
                "dont_inhibit",
            ]
        } else {
            vec!["n"]
        };
        if named && scoped {
            flags.push("device_inclusive");
        }
        if release {
            flags.extend(if named {
                ["locked", "release"]
            } else {
                ["l", "r"]
            });
        }
        let mask = if taken { 0 } else { tag_bits(n.slot) };
        let shared = ["n", "non_consuming", "ignore_mods"];
        let wrong = taken && shared.iter().any(|f| b.flags.contains(*f));
        if wrong || b.mask != mask || flags.iter().any(|f| !b.flags.contains(*f)) {
            bail!("this Hyprland takes key bindings in another way than Quick write needs");
        }
    }
    Ok(())
}

/// Hyprland's modifier bits a hold key can set.
fn own_masks(key: HoldKey) -> &'static [u32] {
    match key.modifier() {
        Some(Modifier::Control) => &[4],
        Some(Modifier::Shift) => &[1],
        Some(Modifier::Option) => &[128, 8],
        None => &[],
    }
}

/// The user's bind that already means something for holding `keys`.
fn user_bind<'a>(binds: &'a [UserBind], keys: &Combo) -> Option<(HoldKey, &'a UserBind)> {
    let is_key = |b: &UserBind, k: HoldKey| {
        b.key == format!("code:{}", k.code())
            || k.keysyms()
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&canonical_key(&b.key)))
    };
    for b in binds {
        if b.is_ours() || !(b.submap.is_empty() || b.universal) {
            continue;
        }
        for k in keys {
            // A release bind of a modifier is written with its own mask.
            let alone = b.mask == 0 || own_masks(*k).contains(&b.mask);
            let pair = keys
                .iter()
                .any(|o| o != k && own_masks(*o).contains(&b.mask));
            if is_key(b, *k) && (alone || pair || b.ignore_mods) {
                return Some((*k, b));
            }
        }
    }
    None
}

// ----------------------------------------------------------------- backend

/// Test only: bind every keyboard, virtual ones included, so that
/// `hold-key --key Control_R` can drive a hold. Any value but `1` keeps the
/// binds on the physical keyboards.
pub const TEST_UNSCOPED_ENV: &str = "WLROOTS_BRIDGE_TEST_QW_UNSCOPED";

fn unscoped(value: Option<&str>) -> bool {
    value == Some("1")
}

pub fn test_unscoped() -> bool {
    unscoped(std::env::var(TEST_UNSCOPED_ENV).ok().as_deref())
}

/// Accepted: exactly what was run, and later patch releases of it. An
/// `hyprland.conf` only exists up to 0.56.
fn version_ok(v: &str, is_conf: bool) -> bool {
    let mut parts = v
        .trim_start_matches('v')
        .split(['.', '-'])
        .map(|p| p.parse::<u32>().ok());
    let mut next = || parts.next().flatten();
    match (next(), next(), next()) {
        (Some(0), Some(56), Some(2..)) => true,
        (Some(0), Some(57), Some(2..)) => !is_conf,
        _ => false,
    }
}

/// What users should know, in their words.
pub fn notes(is_conf: bool) -> Vec<String> {
    let mut out = vec![
        "Close your app launcher before you dictate: the text can go into the launcher instead of your app. Quick write only notices fuzzel, rofi, wofi, walker and anyrun.".to_owned(),
        "After Claude is closed, Hyprland keeps the window rules of the Quick write card, switched off, until its configuration is reloaded.".to_owned(),
    ];
    if is_conf {
        out.push("If you add a binding for the Quick write key with \"hyprctl keyword\" while Quick write is on, that key does nothing in your apps, also after Claude is closed, until the Hyprland configuration is reloaded.".to_owned());
    } else {
        out.push("If the Quick write key was a function key such as F8, Hyprland 0.56 keeps its binding in the same way.".to_owned());
        out.push("When Quick write changes its keys, Hyprland clears the list of configuration errors it shows. The errors come back when the configuration is reloaded.".to_owned());
    }
    out
}

/// Is the configuration an `hyprland.conf` (else it is Lua)?
pub fn is_conf(sock: &Path) -> Result<bool> {
    let status = ipc::raw(sock, ipc::cmd::STATUS)?;
    Ok(ipc::parse_status(&status)? != Dialect::Lua)
}

/// Can this Hyprland be served? Read-only. `Ok`: see [`is_conf`]; `Err`: the
/// reason, for users.
pub fn check(sock: &Path) -> Result<bool> {
    let is_conf = is_conf(sock)?;
    let v = ipc::json(sock, "version")?;
    let text = v
        .get("version")
        .or_else(|| v.get("tag"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !version_ok(text, is_conf) {
        bail!("{}", refusal(text, is_conf));
    }
    Ok(is_conf)
}

fn refusal(version: &str, is_conf: bool) -> String {
    format!(
        "Quick write is not tested on Hyprland {version:.40} with {} yet. It works on Hyprland 0.56 from 0.56.2 on (hyprland.conf or hyprland.lua) and on 0.57 from 0.57.2 on (hyprland.lua)",
        if is_conf {
            "hyprland.conf"
        } else {
            "hyprland.lua"
        }
    )
}

pub fn record_dir(paths: &Paths) -> Result<PathBuf> {
    records::dir(
        "hyprland",
        &crate::abort::hypr_instance_key(&paths.signature),
    )
}

/// The user has a bind that would go with ours, made after ours.
#[derive(Debug)]
struct Taken(HoldKey);

impl std::fmt::Display for Taken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} has got another binding", self.0.label())
    }
}

impl std::error::Error for Taken {}

/// The binds are in the compositor, under the process's id. The card's rules
/// are shared by processes with the same card.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    slot: usize,
    app_id: String,
    title: String,
    /// The keyboards its hold keys are bound on, for a process that has to bind
    /// them again.
    devices: BTreeSet<String>,
    /// See [`TEST_UNSCOPED_ENV`].
    every_keyboard: bool,
}

impl Data {
    fn new(slot: usize, hud: &HudMatch) -> Self {
        Self {
            slot,
            app_id: hud.app_id.clone(),
            title: hud.title.clone(),
            ..Self::default()
        }
    }

    fn has_card(&self, hud: &HudMatch) -> bool {
        self.app_id == hud.app_id && self.title == hud.title
    }
}

/// A process ended and nobody has given its keys back (yet).
pub fn has_dead(dir: &Path) -> bool {
    records::read_all::<Data>(dir)
        .iter()
        .any(|e| !e.alive && !e.guarded)
}

/// Switch the card's rules off, unless another running process needs them.
/// Call with the lock held.
fn leave_rules(
    sock: &Path,
    is_conf: bool,
    records: &Records,
    pid: u32,
    hud: &HudMatch,
) -> Result<()> {
    let shared = |e: &records::Entry<Data>| e.alive && e.pid != pid && e.data.has_card(hud);
    if records.all::<Data>().iter().any(shared) {
        return Ok(());
    }
    rules_off(sock, is_conf, hud)
}

/// The end of process `me`, run by its guard.
pub fn finish(
    sock: &Path,
    dir: &Path,
    me: records::Process,
    guard: Option<records::Process>,
    hud: &HudMatch,
) -> Result<()> {
    let records = Records::open(dir, std::process::id(), None)?;
    let _lock = records.lock()?;
    if records.all::<Data>().iter().all(|e| !e.is_for(me, guard)) {
        return Ok(());
    }
    let is_conf = is_conf(sock)?;
    remove_process(sock, is_conf, &records, me.pid)?;
    leave_rules(sock, is_conf, &records, me.pid, hud)?;
    records.remove(me.pid);
    Ok(())
}

/// Clean up after dead processes that have no guard. Call with the lock held.
fn clean_dead(sock: &Path, is_conf: bool, records: &Records) -> Result<()> {
    for e in records.others::<Data>() {
        if !e.alive && !e.guarded {
            super::log(format!(
                "removing binds left by a killed process ({})",
                e.pid
            ));
            remove_process(sock, is_conf, records, e.pid)?;
            if !e.data.title.is_empty() {
                let hud = HudMatch {
                    app_id: e.data.app_id.clone(),
                    title: e.data.title.clone(),
                };
                leave_rules(sock, is_conf, records, e.pid, &hud)?;
            }
            records.remove(e.pid);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strays {
    None,
    /// A request failed: some may be there.
    Some,
    All,
}

pub struct Hyprland {
    sock: PathBuf,
    /// See [`is_conf`].
    conf: bool,
    /// The binds for the other keys (`hyprland.conf` only).
    strays: Strays,
    /// What of ours stays in Hyprland ([`conf::left`]).
    left: BTreeSet<String>,
    /// The user was told that a keyboard is left out.
    told_skipped: bool,
    names: Names,
    hud: HudMatch,
    records: Records,
    sub: UnixStream,
    reader: Arc<Mutex<Reader>>,
    unscoped: bool,
    /// As asked for, before refusals.
    roles: Roles,
    /// Bound now.
    keys: BTreeSet<HoldKey>,
    devices: BTreeSet<String>,
    devices_read: Instant,
    /// Keys to take.
    swallow: BTreeSet<SwallowKey>,
    swallow_exists: bool,
    /// The release binds stay on until the taken key is up.
    releases_on: bool,
    /// Something was not confirmed; `tick` does it again.
    swallow_dirty: bool,
    holds_dirty: bool,
    /// The keys could not be bound for want of an answer.
    failed: bool,
    /// Hyprland answered, and the keys are not there as asked for: why. No hold
    /// key works then.
    broken: Option<String>,
    /// How often in a row.
    broken_times: u32,
    /// They were not bound again after a reload: `tick` does it.
    rebind: bool,
    /// See [`Backend::bound_again`].
    news: Option<KeyReport>,
    cleaned: Instant,
    /// `None`: no rules yet. Else whether the HUD may take the focus.
    hud_open: Option<bool>,
    /// The rules are not in that state yet.
    hud_dirty: bool,
    released: bool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Hyprland {
    pub fn start(
        paths: Paths,
        hud: HudMatch,
        guard: Option<records::Process>,
        sink: RawSink,
    ) -> Result<Self> {
        let conf = check(&paths.sock)?;
        if test_unscoped() {
            super::log("test switch: the keys of virtual keyboards count too");
        }
        // Listening before anything is bound, so nothing is missed.
        let sub = crate::ax::connect(&paths.sock2).context("connect Hyprland socket2")?;
        sub.set_read_timeout(None)?;
        let records = Records::open(&record_dir(&paths)?, std::process::id(), guard)?;
        let names = join(&paths.sock, conf, &records, &hud)?;
        let reader = Arc::new(Mutex::new(Reader::default()));
        let (mut stream, shared, marker) = (sub.try_clone()?, reader.clone(), names.marker());
        std::thread::Builder::new()
            .name("hyprland-events".into())
            .spawn(move || {
                let mut pending = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) => break sink(Raw::Lost("Hyprland is gone".into()), Instant::now()),
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            break sink(Raw::Lost(format!("Hyprland: {e}")), Instant::now());
                        }
                    };
                    let now = Instant::now();
                    pending.extend_from_slice(&buf[..n]);
                    if pending.len() > 1 << 20 {
                        pending.clear(); // a runaway line without an end
                    }
                    for line in ipc::take_lines(&mut pending) {
                        for raw in lock(&shared).line(&marker, &line) {
                            sink(raw, now);
                        }
                    }
                }
            })?;
        Ok(Self {
            sock: paths.sock,
            conf,
            strays: Strays::None,
            left: BTreeSet::new(),
            told_skipped: false,
            names,
            hud,
            records,
            sub,
            reader,
            unscoped: test_unscoped(),
            roles: Roles::default(),
            keys: BTreeSet::new(),
            devices: BTreeSet::new(),
            devices_read: Instant::now(),
            swallow: BTreeSet::new(),
            swallow_exists: false,
            releases_on: false,
            swallow_dirty: false,
            holds_dirty: false,
            failed: false,
            broken: None,
            broken_times: 0,
            rebind: false,
            news: None,
            hud_dirty: false,
            cleaned: Instant::now(),
            hud_open: None,
            released: false,
        })
    }

    fn view(&self) -> HyprWindows {
        HyprWindows {
            sock: self.sock.clone(),
            conf: self.conf,
        }
    }

    fn physical(&self) -> Result<BTreeSet<String>> {
        Ok(ipc::physical_names(&ipc::json(&self.sock, "devices")?)
            .into_iter()
            .collect())
    }

    /// The card's rules as `hud_open` says, whatever is there.
    fn sync_hud(&mut self) -> Result<()> {
        let Some(open) = self.hud_open else {
            return Ok(());
        };
        self.hud_dirty = true;
        if self.conf {
            send_all(&self.sock, &conf::rules(&self.hud)?)?;
        } else {
            send(&self.sock, &lua_rules(&self.names, &self.hud))?;
        }
        if open {
            self.switch_hud(true)?;
        }
        self.hud_dirty = false;
        Ok(())
    }

    fn switch_hud(&self, open: bool) -> Result<()> {
        let req = if self.conf {
            conf::rule_enabled(&self.hud, true, !open)
        } else {
            lua_rule_enabled(&self.hud, Some(2), !open)
        };
        send(&self.sock, &req)?;
        if open {
            Ok(())
        } else {
            self.view().look_again()
        }
    }

    /// Requests that remove the binds for the other keys. The hold keys stay:
    /// one can be down.
    fn drop_strays(&mut self) -> Result<Vec<String>> {
        let binds = listed(&self.sock)?;
        self.left = conf::left(&binds, &self.names.marker());
        let mut cmds = conf::unbind(&binds, &self.names.marker(), Part::Holds, &[]);
        cmds.extend(conf::unbind_held(&binds, &self.names));
        let holds = conf::unbind_holds(&self.names, &self.keys);
        cmds.retain(|c| !holds.contains(c));
        Ok(cmds)
    }

    /// One sentence, once, when a keyboard cannot be named in a bind.
    fn skipped_keyboards(&mut self) -> Vec<String> {
        let skipped =
            self.conf && !self.keys.is_empty() && self.devices.iter().any(|d| !conf::can_name(d));
        if !skipped || std::mem::replace(&mut self.told_skipped, true) {
            return Vec::new();
        }
        vec!["One keyboard is left out: its name has characters that hyprland.conf cannot hold. The Quick write key does not work on it.".to_owned()]
    }

    fn record(&self) -> Data {
        Data {
            devices: self.devices.clone(),
            every_keyboard: self.unscoped,
            ..Data::new(self.names.slot, &self.hud)
        }
    }

    /// Bind `self.keys` on `self.devices` and check that they are there. When one
    /// of them cannot be bound any more, [`Self::rebind`] is set: `tick` then goes
    /// through [`Self::set_keys`], which says so.
    fn bind_holds(&mut self) -> Result<()> {
        self.holds_dirty = true;
        // An empty device list could mean "every device": bind nothing.
        let nothing = self.keys.is_empty() || (self.devices.is_empty() && !self.unscoped);
        if self.conf {
            // Nobody else changes such binds meanwhile.
            let _lock = self.records.lock()?;
            self.records.write(&self.record())?;
            let others = others_of(self.records.all(), self.names.pid);
            let binds = listed(&self.sock)?;
            if let Some((key, _)) = conf::in_the_way(&binds, &self.keys) {
                self.rebind = true;
                return Err(Taken(key).into());
            }
            self.left = conf::left(&binds, &self.names.marker());
            let mut cmds = conf::unbind(&binds, &self.names.marker(), Part::Holds, &others);
            if !nothing {
                let devices = (!self.unscoped).then_some(&self.devices);
                let holds = conf::holds(&self.names, &self.keys, devices)?;
                cmds.extend(conf::without(holds, &self.left));
            }
            self.reader_keys();
            send_all(&self.sock, &cmds)?;
            self.strays = Strays::None;
        } else if nothing {
            self.reader_keys();
            send(&self.sock, &lua_no_holds(&self.names))?;
        } else {
            let devices = (!self.unscoped).then_some(&self.devices);
            self.reader_keys();
            send(&self.sock, &lua_hold(&self.names, &self.keys, devices))?;
        }
        if nothing {
            self.holds_dirty = false;
            return Ok(());
        }
        let there = check_holds(
            &listed(&self.sock)?,
            &self.names,
            &self.keys,
            self.conf,
            !self.unscoped,
        );
        self.broken = there.as_ref().err().map(|e| format!("{e:#}"));
        self.broken_times = if there.is_ok() {
            0
        } else {
            self.broken_times + 1
        };
        self.holds_dirty = there.is_err();
        there
    }

    /// What counts from here on, and nothing of it is down.
    fn reader_keys(&self) {
        let mut reader = lock(&self.reader);
        reader.bound = self.keys.clone();
        reader.down.clear();
    }

    /// Make Hyprland take exactly `self.swallow`.
    fn sync_swallow(&mut self) -> Result<()> {
        if !self.swallow_exists && self.swallow.is_empty() && !self.swallow_dirty {
            return Ok(());
        }
        self.swallow_dirty = true;
        // The release of a taken key is still to be reported.
        let release = !self.swallow.is_empty() || !lock(&self.reader).taken.is_empty();
        if self.conf {
            let marker = self.names.marker();
            let binds = listed(&self.sock)?;
            self.left = conf::left(&binds, &marker);
            let mut cmds = conf::unbind(&binds, &marker, Part::Swallow, &[]);
            let mut new = conf::swallow(&self.names, &self.swallow, release);
            if self.strays == Strays::All {
                new.extend(conf::held(&self.names, &self.swallow));
            }
            cmds.extend(conf::without(new, &self.left));
            send_all(&self.sock, &cmds)?;
            self.swallow_exists = true;
            self.releases_on = release;
            self.swallow_dirty = false;
            return Ok(());
        }
        if !self.swallow_exists {
            send(&self.sock, &lua_swallow_create(&self.names))?;
            self.swallow_exists = true;
        }
        if let Err(e) = send(
            &self.sock,
            &lua_swallow(&self.names, &self.swallow, release),
        ) {
            // Whatever is there: the next try starts from nothing.
            self.swallow_exists = false;
            return Err(e);
        }
        self.releases_on = release;
        self.swallow_dirty = false;
        Ok(())
    }
}

/// Register with a free slot, and clear what killed processes left.
fn join(sock: &Path, is_conf: bool, records: &Records, hud: &HudMatch) -> Result<Names> {
    let _lock = records.lock()?;
    clean_dead(sock, is_conf, records)?;
    let others = records.others::<Data>();
    let slot = (0..SLOTS)
        .find(|s| others.iter().all(|e| e.data.slot != *s))
        .ok_or_else(|| anyhow!("Quick write already runs in {SLOTS} other Claude profiles"))?;
    records.write(&Data::new(slot, hud))?;
    Ok(Names {
        pid: std::process::id(),
        slot,
    })
}

/// Swallowed keys the user has binds for: Hyprland runs both.
fn also_bound(binds: &[UserBind], keys: &BTreeSet<SwallowKey>) -> Vec<String> {
    let canonical = |k: &str| match k {
        "code:112" => "prior".to_owned(),
        "code:117" => "next".to_owned(),
        "code:9" => "escape".to_owned(),
        "code:36" => "return".to_owned(),
        "code:23" => "tab".to_owned(),
        other => canonical_key(other),
    };
    keys.iter()
        .filter(|key| {
            let (name, ctrl) = swallow_key(**key);
            binds.iter().any(|b| {
                !b.is_ours()
                    && (b.submap.is_empty() || b.universal)
                    && !b.release
                    && (b.ignore_mods || b.mask == if ctrl { 4 } else { 0 })
                    && canonical(&b.key) == name.to_ascii_lowercase()
            })
        })
        .map(|key| {
            let (name, ctrl) = swallow_key(*key);
            format!(
                "{}{name} is bound in your Hyprland configuration and still does that too",
                if ctrl { "Ctrl+" } else { "" }
            )
        })
        .collect()
}

impl Backend for Hyprland {
    fn caps(&self) -> Caps {
        let mut notes = notes(self.conf);
        if let Some(why) = &self.broken {
            notes.insert(0, format!("The Quick write key does not work here: {why}."));
        }
        Caps {
            keys: if self.broken.is_none() {
                "modifier"
            } else {
                "none"
            },
            stray: true,
            swallow: true,
            clipboard: false,
            hud: "managed",
            hud_over_fullscreen: true,
            window: true,
            field: false,
            hold_keys: HoldKeys::new(&super::BY_CODE),
            notes,
            setup: Vec::new(),
        }
    }

    fn set_keys(&mut self, roles: &Roles) -> KeyReport {
        let mut report = KeyReport::default();
        let mut keys = BTreeSet::new();
        self.roles = roles.clone();
        self.failed = false;
        self.rebind = false;
        let binds = match listed(&self.sock) {
            Ok(b) => b,
            Err(e) => {
                // Any of the keys could be the user's own.
                self.failed = true;
                let why = format!("your Hyprland key bindings could not be read: {e:#}");
                for role in roles.0.keys() {
                    report.refused.insert(*role, why.clone().into());
                }
                return report;
            }
        };
        for (role, combo) in &roles.0 {
            let there = user_bind(&binds, combo);
            let in_the_way = || conf::in_the_way(&binds, combo).filter(|_| self.conf);
            if let Some((key, b)) = there.or_else(in_the_way) {
                let why = Refused::owned(key.label(), "Hyprland", &b.shown());
                report.refused.insert(*role, why);
            } else {
                keys.extend(combo);
                report.bound.push(*role);
            }
        }
        let devices = match self.physical() {
            Ok(d) => d,
            Err(e) => {
                super::log(format!("cannot list keyboards: {e:#}"));
                self.devices.clone()
            }
        };
        self.devices_read = Instant::now();
        // It speaks of the last attempt, and none is wanted now. The app offers
        // its keys again when it hears of that: not for ever.
        if keys.is_empty() && self.broken_times < BROKEN_TRIES {
            self.broken = None;
        }
        // Binding again in the middle of a key press would lose it.
        if keys == self.keys && devices == self.devices && !self.holds_dirty {
            return report;
        }
        self.keys = keys;
        self.devices = devices;
        report.notes = self.skipped_keyboards();
        if let Err(e) = self.bind_holds() {
            self.failed = true;
            // Another process has the lock: `tick` tries again, and nothing was
            // done that had to be undone.
            let busy = e.is::<records::Busy>();
            self.rebind |= busy;
            report.fail(&format!("{e:#}"));
            self.keys.clear();
            if !busy && let Err(e) = self.bind_holds() {
                super::log(format!("undoing the binds: {e:#}"));
            }
        }
        report
    }

    fn recheck(&mut self) -> KeyReport {
        let roles = self.roles.clone();
        self.set_keys(&roles)
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        self.news.take()
    }

    /// Lua binds switch themselves, in the press handler (see the module text).
    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()> {
        // A second key into a hold: both are hold keys, so nothing is missing.
        if !self.conf || self.strays == Strays::All {
            return Ok(());
        }
        let mut cmds = if self.strays == Strays::None {
            Vec::new()
        } else {
            self.drop_strays()?
        };
        let devices = (!self.unscoped).then_some(&self.devices);
        let mut new = conf::strays(&self.names, &self.keys, held, devices)?;
        new.extend(conf::held(&self.names, &self.swallow));
        cmds.extend(conf::without(new, &self.left));
        self.strays = Strays::Some;
        send_all(&self.sock, &cmds).context("the other keys cannot be watched")?;
        self.strays = Strays::All;
        super::check_watch_time(pressed)
    }

    fn unwatch(&mut self) {
        if self.strays == Strays::None {
            return;
        }
        self.strays = Strays::Some;
        match self
            .drop_strays()
            .and_then(|cmds| send_all(&self.sock, &cmds))
        {
            Ok(()) => self.strays = Strays::None,
            // They only report. `tick` goes on.
            Err(e) => super::log(format!("the other keys are still watched: {e:#}")),
        }
    }

    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        let want: BTreeSet<SwallowKey> = keys.iter().copied().collect();
        if self.swallow != want || self.swallow_dirty {
            self.swallow = want;
            self.sync_swallow()?;
        }
        if self.swallow.is_empty() {
            return Ok(Vec::new());
        }
        let binds = listed(&self.sock)?;
        Ok(also_bound(&binds, &self.swallow))
    }

    fn hud_prepare(&mut self) -> Result<()> {
        self.hud_open = Some(false);
        self.sync_hud()
    }

    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()> {
        self.view().place(id, x, y)
    }

    fn hud_open(&mut self, open: bool) -> Result<()> {
        if self.hud_dirty {
            self.sync_hud()?;
        }
        if self.hud_open.is_some_and(|now| now != open) {
            self.hud_open = Some(open);
            self.hud_dirty = true;
            self.switch_hud(open)?;
            self.hud_dirty = false;
        }
        Ok(())
    }

    fn tells_lock(&self) -> bool {
        true
    }

    fn locked(&self) -> Option<bool> {
        is_locked(&self.sock)
    }

    fn refresh(&mut self, what: Refresh) -> Vec<String> {
        let mut problems = Vec::new();
        if what != Refresh::Reload {
            return problems;
        }
        // Binds, rules and Lua globals are gone.
        if let Err(e) = self.sync_hud() {
            problems.push(format!("window rules after a reload: {e:#}"));
        }
        self.swallow_exists = false;
        self.strays = Strays::None;
        self.left.clear();
        self.broken = None;
        self.broken_times = 0;
        if let Err(e) = self.sync_swallow() {
            problems.push(format!("taking keys after a reload: {e:#}"));
        }
        self.keys.clear();
        self.devices.clear();
        let roles = self.roles.clone();
        let report = self.set_keys(&roles);
        problems.extend(report.problems());
        problems.extend(report.notes.iter().cloned());
        self.news = Some(report);
        self.rebind = self.failed;
        problems
    }

    fn set_guard(&mut self, guard: records::Process) -> Result<()> {
        let records = &mut self.records;
        let _lock = records.lock()?;
        records.set_guard(guard)
    }

    fn tick(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.strays == Strays::Some {
            self.unwatch();
        }
        let release_over =
            self.releases_on && self.swallow.is_empty() && lock(&self.reader).taken.is_empty();
        if (self.swallow_dirty || release_over)
            && let Err(e) = self.sync_swallow()
        {
            super::log(format!("the taken keys: {e:#}"));
        }
        if self.hud_dirty
            && let Err(e) = self.sync_hud()
        {
            super::log(format!("the card's rules: {e:#}"));
        }
        if self.rebind {
            let roles = self.roles.clone();
            let had = |c: &Combo| c.iter().all(|k| self.keys.contains(k));
            let had: Vec<_> = roles.0.iter().filter(|(_, c)| had(c)).collect();
            let mut report = self.set_keys(&roles);
            self.news = Some(report.clone());
            // Only what is new.
            report
                .refused
                .retain(|r, _| had.iter().any(|(h, _)| *h == r));
            problems.extend(report.problems());
            self.rebind = self.failed && self.broken_times < BROKEN_TRIES;
        } else if self.holds_dirty
            && let Err(e) = self.bind_holds()
        {
            super::log(format!("the hold keys: {e:#}"));
        }
        if self.cleaned.elapsed() >= CLEAN_EVERY {
            self.cleaned = Instant::now();
            let clean = self
                .records
                .lock()
                .and_then(|_lock| clean_dead(&self.sock, self.conf, &self.records));
            if let Err(e) = clean {
                super::log(format!("leftovers of a killed process: {e:#}"));
            }
        }
        if self.devices_read.elapsed() < DEVICE_POLL || self.keys.is_empty() || self.unscoped {
            return problems;
        }
        self.devices_read = Instant::now();
        // Not while a hold key is down: its release would be lost.
        if lock(&self.reader).is_held() {
            return problems;
        }
        match self.physical() {
            Ok(now) if now != self.devices => {
                super::log("the keyboards changed");
                self.devices = now;
                if let Err(e) = self.bind_holds() {
                    super::log(format!("binding the new keyboards: {e:#}"));
                }
                problems.extend(self.skipped_keyboards());
            }
            Ok(_) => {}
            Err(e) => super::log(format!("cannot list keyboards: {e:#}")),
        }
        problems
    }

    fn shutdown(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = self.sub.shutdown(std::net::Shutdown::Both);
        // Without the lock as well: it is better to have the binds gone.
        let lock = self.records.lock();
        let binds = remove_process(&self.sock, self.conf, &self.records, self.names.pid);
        let rules = match lock {
            Ok(_lock) if self.hud_open.is_some() => leave_rules(
                &self.sock,
                self.conf,
                &self.records,
                self.names.pid,
                &self.hud,
            ),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        };
        match binds.and(rules) {
            Ok(()) => self.records.remove(self.names.pid),
            // The record stays: the guard goes on.
            Err(e) => super::log(format!("cleaning up: {e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names() -> Names {
        Names { pid: 77, slot: 0 }
    }

    #[test]
    fn tags_and_spellings_are_unique_per_slot() {
        assert_eq!(
            tag_mask(0),
            "SHIFT + CAPS + CTRL + ALT + MOD2 + MOD3 + SUPER + MOD5 + "
        );
        let masks: BTreeSet<String> = (0..SLOTS).map(tag_mask).collect();
        assert_eq!(masks.len(), SLOTS);
        for name in ["Escape", "Return", "Tab", "Prior", "Next"] {
            let all: BTreeSet<String> = (0..SLOTS).map(|s| odd_spelling(name, s)).collect();
            assert_eq!(all.len(), SLOTS, "{name}");
            for s in all {
                assert!(s.eq_ignore_ascii_case(name));
                assert_ne!(s, name);
                assert_ne!(s, name.to_uppercase());
                assert_ne!(s, name.to_lowercase());
                assert_ne!(s, "EsCaPe", "abort-watch's spelling");
            }
        }
    }

    #[test]
    fn hold_script() {
        let devs = BTreeSet::from(["kbd\"x".to_owned()]);
        let keys = BTreeSet::from([HoldKey::RightControl, HoldKey::RightShift]);
        let s = lua_hold(&names(), &keys, Some(&devs));
        assert!(s.starts_with("eval "));
        assert!(
            s.contains("ipairs({105, 62})") && s.contains("ipairs({})"),
            "{s}"
        );
        assert!(s.contains(r#"device = {inclusive = true, list = {"kbd\"x"}}"#));
        assert!(s.contains("release = true, locked = true"));
        assert!(s.contains(r#""claude-qw-77 down ""#));
        for flag in [
            "non_consuming",
            "dont_inhibit",
            "ignore_mods",
            "transparent",
            "submap_universal",
        ] {
            assert!(s.contains(&format!("{flag} = true")), "{flag}");
        }
        // Every bind carries the tag but the one for a press that takes its key.
        assert_eq!(s.matches("hl.bind(").count(), 7);
        assert_eq!(s.matches(&lua_str(&tag_mask(0))).count(), 5);
        assert!(!lua_hold(&names(), &keys, None).contains("device ="));
    }

    #[test]
    fn swallow_scripts() {
        let s = lua_swallow_create(&names());
        assert_eq!(s.matches("P.down[").count(), 6);
        // With any modifiers, and nothing a user writes: safe to remove.
        assert_eq!(s.matches("P.held[").count(), 5);
        assert!(s.contains(&lua_str(&format!(
            "{}{}",
            tag_mask(0),
            odd_spelling("Escape", 0)
        ))));
        assert_eq!(s.matches("P.up[").count(), 5, "Return once");
        assert!(s.contains("\"CTRL + "));
        assert!(!s.contains("\"Escape\""), "never the user's spelling");
        let on = lua_swallow(&names(), &BTreeSet::from([SwallowKey::Escape]), true);
        assert!(on.contains("local on = {true, false, false, false, false, false}"));
        assert!(on.contains("P.want = {true, false, false, false, false}"));
        let ctrl = lua_swallow(&names(), &BTreeSet::from([SwallowKey::CtrlReturn]), true);
        assert!(ctrl.contains("P.want = {false, false, false, false, false}"));
        // Expired objects crash Hyprland 0.56 on remove().
        for s in [lua_remove_process(5), s] {
            assert!(s.contains("if tostring(b) ~= \"HL.Keybind(expired)\" then"));
        }
        // On 0.56 a bind without modifiers is never removed.
        for s in [lua_remove_process(5), lua_no_holds(&names())] {
            assert!(s.contains("drop_press(); drop_binds(P.hold)"));
            assert!(s.contains(
                "elseif tostring(e.bind) ~= \"HL.Keybind(expired)\" then e.bind:set_enabled(false)"
            ));
        }
    }

    #[test]
    fn rule_script() {
        let hud = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        let s = lua_rules(&names(), &hud);
        assert!(s.contains(
            r#"match = {class = "^com\\.anthropic\\.Claude$", title = "^Claude Quick write$"}"#
        ));
        assert_eq!(s.matches("hl.window_rule(").count(), 2);
        assert!(
            lua_rule_enabled(&hud, Some(2), false).contains("if i == 2 then r:set_enabled(false)")
        );
        assert!(lua_rule_enabled(&hud, None, false).contains("if true then"));
    }

    #[test]
    fn events_make_pairs_and_edges() {
        let mut r = Reader {
            bound: HoldKey::all().collect(),
            ..Reader::default()
        };
        let m = "claude-qw-77";
        let mut key = |s: &str| r.line(m, &format!("custom>>claude-qw-77 {s}"));
        let press = |key, with| vec![Raw::Key(KeyEvent::Press { key, with })];
        assert_eq!(key("down 105"), press(HoldKey::RightControl, None));
        assert_eq!(
            key("down 62"),
            press(HoldKey::RightShift, Some(HoldKey::RightControl))
        );
        assert_eq!(key("up 105"), vec![Raw::Key(KeyEvent::Release)]);
        assert_eq!(
            key("down 105"),
            press(HoldKey::RightControl, Some(HoldKey::RightShift))
        );
        key("up 105");
        key("up 62");
        assert_eq!(key("stray"), vec![Raw::Key(KeyEvent::Stray)]);
        assert_eq!(key("down 62"), press(HoldKey::RightShift, None));
        assert_eq!(key("down 38"), vec![]);
        // The release is reported for the key that was taken.
        assert_eq!(
            key("sd ctrl-return"),
            vec![Raw::Swallowed(SwallowKey::CtrlReturn, true)]
        );
        assert_eq!(
            key("su Return"),
            vec![Raw::Swallowed(SwallowKey::CtrlReturn, false)]
        );
        assert_eq!(key("su Return"), vec![], "a Return that was not taken");
        // 0.56 with Lua: a key without a symbol runs all of them.
        key("down 105");
        assert_eq!(key("none"), vec![Raw::Key(KeyEvent::Stray)]);
        assert_eq!(key("down 105"), press(HoldKey::RightControl, None));
        key("up 105");
        // The same during a real hold: a stray comes first, not a new press.
        assert_eq!(key("down 105"), press(HoldKey::RightControl, None));
        assert_eq!(key("down 105"), vec![Raw::Key(KeyEvent::Stray)]);
        key("down 62");
        assert_eq!(key("none"), vec![Raw::Key(KeyEvent::Stray)]);
        assert_eq!(key("up 105"), vec![Raw::Key(KeyEvent::Release)]);
        // Another process, another program.
        assert_eq!(r.line(m, "custom>>claude-qw-7 down 105"), vec![]);
        assert_eq!(r.line(m, "custom>>claude-qw-777 down 105"), vec![]);
        assert_eq!(
            r.line(m, "openwindow>>a,1,b,c"),
            vec![Raw::Mapped, Raw::Focus]
        );
        assert_eq!(r.line(m, "activewindowv2>>55"), vec![Raw::Focus]);
        assert_eq!(
            r.line(m, "configreloaded>>"),
            vec![Raw::Refresh(Refresh::Reload), Raw::Focus]
        );
        assert!(!r.is_held(), "key state does not survive a reload");
    }

    #[test]
    fn windows_and_monitors() {
        let mons = parse_monitors(&json!([
            {"id":0,"name":"A","x":0,"y":0,"width":3840,"height":2160,"scale":1.6,"transform":0,"reserved":[0,26,0,0]},
            {"id":1,"name":"B","x":2400,"y":0,"width":1920,"height":1080,"scale":1.0,"transform":1,"reserved":[0,0,0,40]}
        ]));
        assert_eq!((mons[0].area.y, mons[0].area.height), (26, 1324));
        assert_eq!((mons[1].area.width, mons[1].area.height), (1080, 1880));
        let wins = parse_clients(
            &json!([
              {"address":"0x55a","stableId":"18000005","mapped":true,"at":[12,38],"size":[600,400],"monitor":1,
               "class":"foot","title":"t","pid":9},
              {"address":"0x55b","mapped":true,"at":[0,0],"size":[1,1],"monitor":0,"class":"old","title":"no id","pid":9},
              {"address":"0x55c","stableId":"ffffffffffffffff","mapped":true,"at":[0,0],"size":[1,1],"class":"big","title":"","pid":9}
            ]),
            &mons,
        );
        assert_eq!(wins.len(), 1, "a window without a usable id is not listed");
        assert_eq!(wins[0].0, "0x55a");
        assert_eq!(wins[0].1.id, 0x1800_0005);
        assert_eq!(wins[0].1.workarea, Some(mons[1].area));
    }

    #[test]
    fn launchers_take_the_keyboard() {
        // `j/layers` on 0.56.2 with fuzzel open.
        let with = |ns: &str| {
            json!({"Virtual-1": {"levels": {"0": [], "2": [
                {"address":"0x1","x":0,"y":0,"w":1920,"h":26,"namespace":"waybar","pid":5},
            ], "3": [
                {"address":"0x2","x":769,"y":355,"w":382,"h":370,"alpha":1,"namespace":ns,"pid":6}
            ]}}})
        };
        assert!(launcher_open(&with("launcher")));
        assert!(!launcher_open(&with("notifications")));
        assert!(!launcher_open(&json!({})));
    }

    #[test]
    fn user_binds() {
        // `hyprctl binds` on 0.56.2.
        let text = "bindrnd\n\tmodmask: 4\n\tsubmap: \n\tkey: Control_R\n\tkeycode: 0\n\tcatchall: false\n\tdescription: Dictation\n\tdispatcher: __lua\n\targ: 82\n\n\
bindd\n\tmodmask: 64\n\tsubmap: \n\tkey: code:62\n\tkeycode: 0\n\tdescription: x\n\n\
bindd\n\tmodmask: 0\n\tsubmap: resize\n\tkey: code:108\n\tkeycode: 0\n\tdescription: x\n\n\
bindlrnd\n\tmodmask: 255\n\tsubmap: \n\tkey: SHIFT + CAPS + MOD5 + code:62\n\tkeycode: 0\n\tdescription: claude-qw-9\n\n";
        let binds = parse_binds(text);
        assert_eq!(binds.len(), 4);
        assert!(binds[0].release && !binds[1].release);
        assert_eq!(binds[3].key, "code:62");
        let c = |k: &[HoldKey]| k.iter().copied().collect::<Combo>();
        let hit = user_bind(&binds, &c(&[HoldKey::RightControl])).unwrap();
        assert_eq!(hit.1.shown(), "\"Dictation\"");
        assert_eq!(binds[2].shown(), "\"x\" in the submap \"resize\"");
        assert!(
            user_bind(&binds, &c(&[HoldKey::RightShift])).is_none(),
            "Super + it"
        );
        assert!(
            user_bind(&binds, &c(&[HoldKey::RightOption])).is_none(),
            "submap"
        );
        assert!(user_bind(&binds, &c(&[HoldKey::RightControl, HoldKey::RightShift])).is_some());
        // Written without spaces.
        let tight = parse_binds("bindd\n\tmodmask: 4\n\tsubmap: \n\tkey: CTRL+code:105\n");
        assert!(user_bind(&tight, &c(&[HoldKey::RightControl])).is_some());
        let pair = parse_binds("bindd\n\tmodmask: 4\n\tsubmap: \n\tkey: Shift_R\n");
        assert!(user_bind(&pair, &c(&[HoldKey::RightControl, HoldKey::RightShift])).is_some());
        assert!(user_bind(&pair, &c(&[HoldKey::RightShift])).is_none());
    }

    #[test]
    fn positions_mean_the_first_layout() {
        // `us(dvorak),us` with US on: V of the US layout ran the user's Ctrl+K.
        let w = HyprWindows {
            sock: "/nonexistent".into(),
            conf: false,
        };
        assert_eq!(w.position_layout(), Some(0));
    }

    #[test]
    fn cards_with_another_title_have_other_rules() {
        let rules = |title: &str| {
            let hud = HudMatch {
                app_id: "a.b".into(),
                title: title.into(),
            };
            lua_rules(&names(), &hud)
        };
        assert!(rules("One").contains(r#"name = "claude-quick-write a.b One""#));
        assert!(rules("Two").contains(r#"name = "claude-quick-write-passive a.b Two""#));
    }

    #[test]
    fn the_hold_binds_are_checked() {
        let n = names();
        let keys = BTreeSet::from([HoldKey::RightControl]);
        // `hyprctl binds` on 0.56.2 and 0.57.2.
        let old = |f: &str, mask: u32, code: u8| {
            format!(
                "bind{f}\n\tmodmask: {mask}\n\tsubmap: \n\tkey: SHIFT + code:{code}\n\tkeycode: 0\n\tdescription: claude-qw-77\n\n"
            )
        };
        let all = "non_consuming, transparent, ignore_mods, dont_inhibit, submap_universal, device_inclusive";
        let new = |f: &str, code: u8| {
            format!(
                "bind\n\tflags: {f}\n\tmodmask: 255\n\tsubmap: \n\tkey: SHIFT + code:{code}\n\tkeycode: {code}\n\tdescription: claude-qw-77\n\n"
            )
        };
        let ok = |t: &[String], conf| check_holds(&parse_binds(&t.concat()), &n, &keys, conf, true);
        let good = [
            old("nd", 255, 105),
            old("lrnd", 255, 105),
            old("nd", 255, NO_KEY),
        ];
        assert!(ok(&good, false).is_ok());
        assert!(ok(&good[..2], false).is_err(), "no sentinel");
        assert!(ok(&good[..2], true).is_ok(), "hyprland.conf needs none");
        assert!(ok(&[old("nd", 255, 105)], true).is_err(), "no release bind");
        assert!(ok(&[good[0].clone(), good[0].clone(), good[1].clone()], true).is_err());
        assert!(
            ok(&[good[0].clone(), old("rnd", 255, 105)], true).is_err(),
            "not locked"
        );
        assert!(
            ok(&[old("d", 255, 105), good[1].clone()], true).is_err(),
            "consuming"
        );
        assert!(
            ok(&[old("nd", 4, 105), good[1].clone()], true).is_err(),
            "another mask"
        );
        let up = format!("locked, release, {all}");
        let good = [new(all, 105), new(&up, 105), new(all, NO_KEY)];
        assert!(ok(&good, false).is_ok());
        for gone in all.split(", ") {
            let less = up.replace(&format!(", {gone}"), "");
            let bad = [good[0].clone(), new(&less, 105), good[2].clone()];
            assert!(ok(&bad, false).is_err(), "{gone}");
        }
    }

    #[test]
    fn user_binds_on_057() {
        // `hyprctl binds` on 0.57.2.
        let text = "bind\n\tflags: release, non_consuming\n\tmodmask: 4\n\tsubmap: \n\tkey: Control_R\n\tkeycode: 0\n\tdescription: u1\n\n\
bind\n\tflags: non_consuming, transparent, ignore_mods\n\tmodmask: 64\n\tsubmap: \n\tkey: SUPER + code:62\n\tkeycode: 62\n\tdescription: u2\n\n\
bind\n\tflags: submap_universal\n\tmodmask: 0\n\tsubmap: resize\n\tkey: code:108\n\tkeycode: 108\n\tdescription: u3\n\n\
bind\n\tflags: \n\tmodmask: 0\n\tsubmap: resize\n\tkey: Escape\n\tdescription: u4\n";
        let binds = parse_binds(text);
        for (key, name) in [
            (HoldKey::RightControl, "u1"),
            (HoldKey::RightShift, "u2"),
            (HoldKey::RightOption, "u3"),
        ] {
            let hit = user_bind(&binds, &Combo::from([key])).unwrap();
            assert_eq!(hit.1.description, name);
        }
        assert!(also_bound(&binds, &BTreeSet::from([SwallowKey::Escape])).is_empty());
    }

    #[test]
    fn keys_the_user_has_binds_for() {
        let b = parse_binds(
            "bindd\n\tmodmask: 0\n\tsubmap: \n\tkey: Escape\n\nbindd\n\tmodmask: 0\n\tsubmap: \n\tkey: Page_Up\n\nbindd\n\tmodmask: 64\n\tsubmap: \n\tkey: Tab\n",
        );
        let n = also_bound(&b, &SWALLOW_KEYS.into_iter().collect());
        assert_eq!(n.len(), 2, "{n:?}");
        assert!(n[0].starts_with("Escape is bound"));
        // Key symbols can be written as numbers.
        let b = parse_binds(
            "bindd\n\tmodmask: 0\n\tsubmap: \n\tkey: 0xFF1B\n\nbindd\n\tmodmask: 0\n\tsubmap: \n\tkey: 0xffe4\n",
        );
        assert_eq!(
            also_bound(&b, &BTreeSet::from([SwallowKey::Escape])).len(),
            1
        );
        assert!(user_bind(&b, &Combo::from([HoldKey::RightControl])).is_some());
    }

    #[test]
    fn only_verified_versions() {
        for ok in [
            "0.56.2", "v0.56.2", "0.56.3", "0.56.2-1", "0.57.2", "0.57.3",
        ] {
            assert!(version_ok(ok, false), "{ok}");
            assert_eq!(version_ok(ok, true), ok.contains("0.56"), "{ok}");
        }
        for no in [
            "0.56.1", "0.56", "0.55.4", "0.57.0", "0.57.1", "0.58.0", "1.56.2", "git", "",
        ] {
            assert!(!version_ok(no, false) && !version_ok(no, true), "{no}");
        }
        let why = refusal("0.55.4", true);
        for part in ["0.55.4 with hyprland.conf", "0.56.2", "0.57.2"] {
            assert!(why.contains(part), "{why}");
        }
    }

    #[test]
    fn test_switch_fails_closed() {
        assert!(unscoped(Some("1")));
        for v in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
        ] {
            assert!(!unscoped(v), "{v:?}");
        }
    }

    #[test]
    fn a_function_key_is_taken() {
        let keys = BTreeSet::from([HoldKey::RightControl, HoldKey::F(8)]);
        let s = lua_hold(&names(), &keys, None);
        assert!(s.contains("ipairs({105})") && s.contains("ipairs({74})"));
        // With the empty mask, and so that 0.57 passes on the other keys.
        assert!(s.contains(r#"hl.bind("code:" .. c, function()"#));
        assert!(s.contains("{auto_consuming = true, dont_inhibit = true, transparent = true"));
        assert_ne!(other_bits(0), tag_bits(0));

        let n = names();
        let one = |flags: &str, mask: u32| {
            format!(
                "bind\n\tflags: {flags}\n\tmodmask: {mask}\n\tsubmap: \n\tkey: code:74\n\tkeycode: 74\n\tdescription: claude-qw-77\n\n"
            )
        };
        let shared = "non_consuming, transparent, ignore_mods, dont_inhibit, submap_universal, device_inclusive";
        let up = one(&format!("locked, release, {shared}"), 255);
        let other = one(shared, other_bits(0));
        let good = "transparent, dont_inhibit, submap_universal, device_inclusive, auto_consuming";
        let key = BTreeSet::from([HoldKey::F(8)]);
        let ok = |down: &str| {
            let t = [down, &up, &other].concat();
            check_holds(&parse_binds(&t), &n, &key, true, true).is_ok()
        };
        assert!(ok(&one(good, 0)));
        assert!(!ok(&one(good, 255)), "Alt+F8 would start it");
        assert!(!ok(&one(shared, 0)), "the app would get it");
        assert!(!ok(&one(&good.replace(", auto_consuming", ""), 0)));
        // `hyprctl binds` on 0.56.2 has letters.
        let old = |flags: &str, mask: u32| {
            format!(
                "bind{flags}\n\tmodmask: {mask}\n\tkey: \n\tkeycode: 74\n\tdescription: claude-qw-77\n\n"
            )
        };
        let both = [old("d", 0), old("lrnd", 255)].concat();
        assert!(check_holds(&parse_binds(&both), &n, &key, true, true).is_ok());
        let shared = [old("nd", 0), old("lrnd", 255)].concat();
        assert!(check_holds(&parse_binds(&shared), &n, &key, true, true).is_err());
        // The user's own.
        let theirs = parse_binds(
            "bindd\n\tmodmask: 0\n\tsubmap: \n\tkey: F8\n\nbindd\n\tmodmask: 64\n\tsubmap: \n\tkey: F9\n",
        );
        assert!(user_bind(&theirs, &Combo::from([HoldKey::F(8)])).is_some());
        assert!(
            user_bind(&theirs, &Combo::from([HoldKey::F(9)])).is_none(),
            "Super+F9"
        );
    }
}
