//! Quick write on sway, over the i3 IPC. Every mechanism here was measured on
//! sway 1.12 or read in its source.
//!
//! **Hold keys.** Per physical keyboard, in the `default` mode, a press and a
//! release `bindcode ... nop claude-qw ...`; the IPC `binding` event carries the
//! `nop` text back. sway handles a grouped keyboard's keys twice: once as the
//! device (only binds with exactly its identifier) and once as the group,
//! which feeds applications. So a device-scoped bind reports the key and the
//! application still gets it, and keys injected by virtual keyboards never
//! trigger it. With `seat * keyboard_grouping none` there is no second pass
//! and the application does not get a bound key.
//!
//! **Other keys during a hold.** sway forgets a pending release bind when
//! another key goes down, so without help a hold would never end. While hold
//! keys are down every other key code is bound with their modifier prefix and
//! reports `stray`.
//!
//! A hold key that is no modifier (F8) would act in the application at every
//! press, so it is also bound without a device, which consumes it (see below).
//! That bind only takes: the device pass reports.
//!
//! **Swallowed keys.** A bind without a device runs in the group pass and does
//! consume the key. Its end is reported together with its press: a release bind
//! in the group pass is not inert. It would have to stay (next paragraph), and
//! with it an input method (fcitx5, ibus) gets the press of the key and never
//! its release, so Enter would repeat for ever.
//!
//! **A release bind is never removed or replaced.** On every key press that
//! matches a release bind sway keeps a raw pointer to it (`held_binding` in
//! `input/keyboard.c`), whether or not there is a press bind, and runs it at
//! the next release; freeing the bind in between is a use after free in the
//! compositor. Which keys are down is not known, so ours stay, also after the
//! end, until sway reloads its configuration. The reload itself has the same
//! fault (sway 1.12): while the key of any release bind is down, the user's own
//! included, it frees the bind under the pointer and sway crashes at the next
//! key event. It is out of our hands; the user is told ([`notes`]). A reload by
//! shortcut is safe: its last key has cleared the pointer.
//! Otherwise ours are inert: they run in the device pass only, so applications and
//! input methods get press and release as before, and nobody listens to their
//! `nop`. All profiles share them; what is
//! there is written down in one file per sway ([`Releases`]).
//!
//! **Rules.** `for_window` / `no_focus` rules cannot be removed at run time
//! (sway has no such command; an identical rule is not added twice). They
//! match nothing but the HUD's app id and title and stay until sway reloads
//! or exits. Everything positional is done per window instead.
//!
//! Several Claude profiles share the binds: the `nop` texts name keys, not
//! roles or processes. Each process records what else it may have in sway
//! ([`records`]); a bind is added only when no other process has it and removed
//! only when none needs it. An IPC call without an answer may still have been
//! carried out: such a bind stays recorded and is dealt with again.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::backend::{Backend, HudMatch, KeyReport, Raw, RawSink, Refresh, Win, Windows};
use super::hold::{Combo, HoldKey, KeyEvent, Modifier, Roles};
use super::lockers;
use super::proto::{Caps, HoldKeys, Refused, Setup, SwallowKey};
use super::records::{self, Records};
use crate::abort::sway as ipc;
use crate::abort::swayconf;
use crate::input::layout::STANDARD_V;
use crate::output::Rect;

/// First word after `nop` in everything this module binds.
const MARKER: &str = "claude-qw";
const GET_TREE: u32 = 4;
const DEFAULT_MODE: &str = "default";
/// Size of one IPC message.
const BATCH_BYTES: usize = 64 << 10;
/// XKB key codes watched during a hold (evdev 1..=247).
const FIRST_CODE: u8 = 9;

// ------------------------------------------------------------- command text

/// A run-time bind. `combo` is what sway sees (`105`, `Ctrl+62`, `Escape`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Bind {
    /// `None`: any keyboard.
    device: Option<String>,
    code: bool,
    release: bool,
    combo: String,
    /// The `nop` argument after [`MARKER`].
    tag: String,
}

impl Bind {
    fn spec(&self, verb: &str) -> String {
        let device = self
            .device
            .as_deref()
            .map(|d| format!(" {}", ipc::cmd::device_arg(d)))
            .unwrap_or_default();
        format!(
            "{}{verb}{}{}{device} --no-repeat --inhibited {}",
            if self.needs_default_mode() {
                ""
            } else {
                "mode default "
            },
            if self.code { "code" } else { "sym" },
            if self.release { " --release" } else { "" },
            self.combo
        )
    }

    /// sway cannot quote inside `mode default ...`, so a keyboard whose
    /// identifier needs quotes is bound with the plain form, which lands in
    /// the current mode.
    fn needs_default_mode(&self) -> bool {
        self.device
            .as_deref()
            .is_some_and(|d| !ipc::is_safe_identifier(d))
    }

    fn add(&self) -> String {
        format!("{} nop {MARKER} {}", self.spec("bind"), self.tag)
    }

    fn remove(&self) -> String {
        self.spec("unbind")
    }

    /// Made by [`swallow_bind`].
    fn is_swallow(&self) -> bool {
        self.tag.starts_with("sd ")
    }
}

/// Modifier names a held key can put on the next key. Right Alt depends on
/// the layout: `Mod5` as AltGr, `Mod1` as a second Alt, none as Compose.
fn modifiers(key: HoldKey) -> &'static [&'static str] {
    match key.modifier() {
        Some(Modifier::Control) => &["Ctrl"],
        Some(Modifier::Shift) => &["Shift"],
        Some(Modifier::Option) => &["Mod5", "Mod1"],
        None => &[],
    }
}

/// `Ctrl+`, `Mod5+` ...: every prefix another key can carry while `held` are down.
fn prefixes(held: &Combo) -> Vec<String> {
    let mut out = vec![String::new()];
    for key in held {
        let mut names: Vec<String> = modifiers(*key).iter().map(|m| format!("{m}+")).collect();
        if matches!(key.modifier(), Some(Modifier::Option) | None) {
            names.push(String::new());
        }
        out = out
            .iter()
            .flat_map(|p| names.iter().map(move |n| format!("{p}{n}")))
            .collect();
    }
    out
}

/// The hold combos of `roles`: single keys, and for a two-key role both press
/// orders (`Ctrl+62`: Right Shift pressed while a Ctrl is down).
fn hold_combos(roles: &Roles) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = roles.keys().iter().map(|k| k.code().to_string()).collect();
    for (first, second) in roles.pairs() {
        for m in modifiers(first) {
            out.insert(format!("{m}+{}", second.code()));
        }
    }
    out
}

/// Every other key while `held` are down, without the combos that mean
/// something themselves.
fn stray_combos(held: &Combo, taken: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for p in prefixes(held) {
        for code in FIRST_CODE..=u8::MAX {
            let combo = format!("{p}{code}");
            if !held.iter().any(|k| k.code() == code) && !taken.contains(&combo) {
                out.push(combo);
            }
        }
    }
    out
}

fn swallow_combo(key: SwallowKey) -> &'static str {
    match key {
        SwallowKey::Escape => "Escape",
        SwallowKey::Return => "Return",
        SwallowKey::CtrlReturn => "Ctrl+Return",
        SwallowKey::Tab => "Tab",
        SwallowKey::PageUp => "Prior",
        SwallowKey::PageDown => "Next",
    }
}

const SWALLOW_KEYS: [SwallowKey; 6] = [
    SwallowKey::Escape,
    SwallowKey::Return,
    SwallowKey::CtrlReturn,
    SwallowKey::Tab,
    SwallowKey::PageUp,
    SwallowKey::PageDown,
];

/// The swallowed `key` with the modifiers of `held`, which are down because the
/// hold keys are. `Ctrl+Return` is always reported as that: whether the Ctrl
/// is a hold is decided later.
fn held_swallow_binds(held: &Combo, key: SwallowKey) -> impl Iterator<Item = Bind> {
    let name = swallow_combo(key);
    let own = (key != SwallowKey::CtrlReturn).then(|| prefixes(held));
    own.into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .map(move |p| match (key, p.as_str()) {
            (SwallowKey::Return, "Ctrl+") => swallow_bind(SwallowKey::CtrlReturn),
            _ => Bind {
                combo: format!("{p}{name}"),
                ..swallow_bind(key)
            },
        })
}

/// There is no release bind for it (see the module text).
fn swallow_bind(key: SwallowKey) -> Bind {
    Bind {
        device: None,
        code: false,
        release: false,
        combo: swallow_combo(key).to_owned(),
        tag: format!("sd {}", key.vk()),
    }
}

fn hold_bind(device: &str, combo: &str, release: bool) -> Bind {
    Bind {
        device: Some(device.to_owned()),
        code: true,
        release,
        combo: combo.to_owned(),
        tag: format!("{} {combo}", if release { "up" } else { "down" }),
    }
}

/// First word of the tag of [`take_bind`].
const TAKE: &str = "take";

/// Keeps the hold key `code` from applications.
fn take_bind(code: u8) -> Bind {
    Bind {
        device: None,
        code: true,
        release: false,
        combo: code.to_string(),
        tag: format!("{TAKE} {code}"),
    }
}

/// Every key the modifier of `key` can come from.
fn alike(key: HoldKey) -> impl Iterator<Item = HoldKey> {
    let same = move |k: &HoldKey| k.modifier() == key.modifier();
    HoldKey::MODIFIERS.into_iter().filter(same)
}

fn stray_bind(device: &str, combo: &str) -> Bind {
    Bind {
        device: Some(device.to_owned()),
        code: true,
        release: false,
        combo: combo.to_owned(),
        tag: "stray".to_owned(),
    }
}

/// The HUD rules, one IPC command each: after a comma sway runs the rest on
/// the focused window. Wayland windows match on `app_id`, XWayland on `class`.
fn hud_rules(hud: &HudMatch) -> Vec<String> {
    let title = hud.title_regex();
    let mut out = Vec::new();
    for attr in ["app_id", "class"] {
        let who = format!("[{attr}=\"{}\" title=\"{title}\"]", hud.app_id_regex());
        out.push(format!("no_focus {who}"));
        for what in ["floating enable", "sticky enable", "border none"] {
            out.push(format!("for_window {who} {what}"));
        }
    }
    out
}

// ------------------------------------------------------------------ events

/// `Ctrl+62` -> Right Shift pressed with Control down, whichever that is.
fn parse_hold_combo(combo: &str) -> Option<(HoldKey, Option<HoldKey>)> {
    let (with, code) = match combo.rsplit_once('+') {
        None => (None, combo),
        Some((m, code)) => (
            Some(
                HoldKey::MODIFIERS
                    .into_iter()
                    .find(|k| modifiers(*k).contains(&m))?,
            ),
            code,
        ),
    };
    Some((HoldKey::from_code(code.parse().ok()?)?, with))
}

/// The command of a `binding` event as raw events of ours.
fn parse_command(command: &str) -> Option<Vec<Raw>> {
    let rest = command
        .trim()
        .strip_prefix("nop ")?
        .strip_prefix(MARKER)?
        .strip_prefix(' ')?;
    if rest == "stray" {
        return Some(vec![Raw::Key(KeyEvent::Stray)]);
    }
    let (kind, arg) = rest.split_once(' ')?;
    match kind {
        "down" => {
            let (key, with) = parse_hold_combo(arg)?;
            Some(vec![Raw::Key(KeyEvent::Press { key, with })])
        }
        "up" => Some(vec![Raw::Key(KeyEvent::Release)]),
        // Reported by the device's own bind, or a virtual keyboard's key.
        TAKE => Some(Vec::new()),
        "sd" => {
            let key = SWALLOW_KEYS.into_iter().find(|k| k.vk() == arg)?;
            Some(vec![Raw::Swallowed(key, true), Raw::Swallowed(key, false)])
        }
        _ => None,
    }
}

fn parse_event(ty: u32, body: &Value) -> Vec<Raw> {
    let change = body.get("change").and_then(Value::as_str).unwrap_or("");
    match ty {
        ipc::EV_BINDING if change == "run" => body
            .pointer("/binding/command")
            .and_then(Value::as_str)
            .map(|c| parse_command(c).unwrap_or_else(|| vec![Raw::OtherBind]))
            .unwrap_or_default(),
        ipc::EV_WINDOW => match change {
            "new" => vec![Raw::Mapped, Raw::Focus],
            "focus" | "close" | "move" | "fullscreen_mode" | "floating" => vec![Raw::Focus],
            _ => Vec::new(),
        },
        ipc::EV_WORKSPACE if change == "reload" => vec![Raw::Refresh(Refresh::Reload), Raw::Focus],
        ipc::EV_WORKSPACE => vec![Raw::Focus],
        ipc::EV_MODE if change == DEFAULT_MODE => vec![Raw::Refresh(Refresh::Retry)],
        ipc::EV_INPUT if change == "added" => body
            .get("input")
            .filter(|i| ipc::is_physical_keyboard(i))
            .and_then(|i| i.get("identifier"))
            .and_then(Value::as_str)
            .filter(|id| ipc::is_bindable_identifier(id))
            .map(|id| Raw::Refresh(Refresh::Keyboard(id.to_owned())))
            .into_iter()
            .collect(),
        ipc::EV_SHUTDOWN => vec![Raw::Lost("sway is shutting down".into())],
        _ => Vec::new(),
    }
}

// ----------------------------------------------------------------- windows

fn rect_of(v: Option<&Value>) -> Option<Rect> {
    let v = v?;
    let n = |k: &str| {
        v.get(k)
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
    };
    let r = Rect {
        x: n("x")?,
        y: n("y")?,
        width: n("width")?,
        height: n("height")?,
    };
    (r.width > 0 && r.height > 0).then_some(r)
}

#[derive(Clone)]
struct TreeCtx {
    scale: f64,
    workarea: Option<Rect>,
}

/// Every window of a `GET_TREE` reply and the id of the focused one.
fn parse_tree(tree: &Value) -> (Vec<Win>, Option<u64>) {
    fn walk(node: &Value, ctx: &TreeCtx, out: &mut Vec<Win>, focused: &mut Option<u64>) {
        let mut ctx = ctx.clone();
        let text = |k: &str| node.get(k).and_then(Value::as_str);
        match text("type") {
            Some("output") => {
                ctx.scale = node
                    .get("scale")
                    .and_then(Value::as_f64)
                    .filter(|s| *s > 0.0)
                    .unwrap_or(1.0);
            }
            Some("workspace") => ctx.workarea = rect_of(node.get("rect")),
            _ => {}
        }
        // Only views have a shell and a pid; split containers have neither.
        if let (Some(id), true) = (
            node.get("id").and_then(Value::as_u64),
            node.get("shell").is_some_and(Value::is_string),
        ) {
            let x11 = |k: &str| {
                node.pointer(&format!("/window_properties/{k}"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let rect = rect_of(node.get("rect"));
            let content = match (rect, rect_of(node.get("window_rect"))) {
                (Some(r), Some(w)) => Some(Rect {
                    x: r.x.saturating_add(w.x),
                    y: r.y.saturating_add(w.y),
                    ..w
                }),
                _ => None,
            };
            if node.get("focused").and_then(Value::as_bool) == Some(true) {
                *focused = Some(id);
            }
            out.push(Win {
                id,
                pid: node
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok())
                    .filter(|p| *p > 0),
                app_id: text("app_id")
                    .map(str::to_owned)
                    .or_else(|| x11("class"))
                    .unwrap_or_default(),
                instance: x11("instance"),
                title: text("name").unwrap_or_default().to_owned(),
                rect,
                content,
                scale: ctx.scale,
                workarea: ctx.workarea,
            });
        }
        for k in ["nodes", "floating_nodes"] {
            for child in node.get(k).and_then(Value::as_array).into_iter().flatten() {
                walk(child, &ctx, out, focused);
            }
        }
    }
    let (mut out, mut focused) = (Vec::new(), None);
    let ctx = TreeCtx {
        scale: 1.0,
        workarea: None,
    };
    walk(tree, &ctx, &mut out, &mut focused);
    (out, focused)
}

struct SwayWindows {
    sock: PathBuf,
}

impl SwayWindows {
    fn tree(&self) -> Result<(Vec<Win>, Option<u64>)> {
        Ok(parse_tree(&ipc::request(&self.sock, GET_TREE, "")?))
    }
}

impl Windows for SwayWindows {
    fn focused(&self) -> Result<Option<Win>> {
        let (wins, focused) = self.tree()?;
        Ok(wins.into_iter().find(|w| Some(w.id) == focused))
    }

    fn list(&self) -> Result<Vec<Win>> {
        Ok(self.tree()?.0)
    }

    fn focus(&self, id: u64) -> Result<()> {
        one(&self.sock, &format!("[con_id={id}] focus"))
    }

    fn position_layout(&self) -> Option<usize> {
        active_layout(&ipc::request(&self.sock, ipc::GET_INPUTS, "").ok()?)
    }

    fn position_matters(&self) -> bool {
        let state = ipc::request(&self.sock, ipc::GET_BINDING_STATE, "");
        let mode = state.ok();
        let mode = mode.as_ref().and_then(|v| v.get("name")?.as_str());
        // Only the binds of this mode are read.
        mode != Some(DEFAULT_MODE)
            || read_user_binds(&self.sock).map_or(true, |u| u.ctrl_v_by_position())
    }

    /// sway's IPC does not tell, and still names the last window as focused.
    /// A running lock program is a sure enough sign to hold keys back; none
    /// proves nothing.
    fn locked(&self) -> Option<bool> {
        lock_program_runs(&self.sock).then_some(true)
    }
}

/// The layout of a `GET_INPUTS` reply, if all keyboards are on the same one:
/// sway does not say which was used last.
fn active_layout(inputs: &Value) -> Option<usize> {
    let mut all = inputs
        .as_array()?
        .iter()
        .filter(|i| ipc::is_physical_keyboard(i))
        .map(|i| i.get("xkb_active_layout_index").and_then(Value::as_u64));
    let first = all.next()??;
    all.all(|n| n == Some(first))
        .then_some(first)?
        .try_into()
        .ok()
}

fn lock_program_runs(sock: &Path) -> bool {
    lockers::running(&lockers::ANY, "SWAYSOCK", sock)
}

pub fn windows(sock: &Path) -> Arc<dyn Windows> {
    Arc::new(SwayWindows {
        sock: sock.to_owned(),
    })
}

fn one(sock: &Path, cmd: &str) -> Result<()> {
    match ipc::run_commands(sock, cmd)?.into_iter().next() {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => bail!("sway: {e}"),
        None => bail!("sway sent no result"),
    }
}

// ---------------------------------------------------- the user's own binds

/// One keyboard bind of the user's configuration, `default` mode.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UserBind {
    code: bool,
    /// A symbol, bound where the configured layout has it.
    to_code: bool,
    device: String,
    flags: Vec<String>,
    mods: BTreeSet<&'static str>,
    keys: BTreeSet<String>,
    /// The line, as shown to users.
    shown: String,
}

/// What the user's configuration already does with keys.
#[derive(Debug, Default)]
struct UserBinds {
    binds: Vec<UserBind>,
    grouping_off: bool,
}

/// One spelling per key: sway and Hyprland take every name xkbcommon knows, in any case,
/// and the keysym as a hexadecimal number.
pub fn canonical_key(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let known = match lower.as_str() {
        "page_up" | "0xff55" => "prior",
        "page_down" | "0xff56" => "next",
        "0xff1b" => "escape",
        "0xff0d" => "return",
        "0xff09" => "tab",
        "0xffe4" => "control_r",
        "0xffe2" => "shift_r",
        "0xffea" => "alt_r",
        "0xfe03" => "iso_level3_shift",
        _ => return key_by_number(&lower).unwrap_or(lower),
    };
    known.to_owned()
}

/// `0xffc5` -> `f8`
fn key_by_number(name: &str) -> Option<String> {
    let n = u32::from_str_radix(name.strip_prefix("0x")?, 16).ok()?;
    let name = xkeysym::Keysym::new(n).name()?;
    let name = name.strip_prefix("XF86XK_").map_or_else(
        || name.strip_prefix("XK_").unwrap_or(name).to_owned(),
        |rest| format!("XF86{rest}"),
    );
    Some(name.to_ascii_lowercase())
}

/// A key combination: canonical modifiers and keys.
fn split_combo(combo: &str) -> (BTreeSet<&'static str>, BTreeSet<String>) {
    let (mut mods, mut keys) = (BTreeSet::new(), BTreeSet::new());
    for part in combo.split('+') {
        let m = match part.to_ascii_lowercase().as_str() {
            "shift" => "Shift",
            "ctrl" | "control" => "Ctrl",
            "alt" | "mod1" => "Mod1",
            "super" | "logo" | "mod4" => "Mod4",
            "mod5" => "Mod5",
            "mod3" => "Mod3",
            "mod2" => "Mod2",
            "lock" => "Lock",
            // A keyboard layout, not a key: taken as if it were on.
            "group1" | "group2" | "group3" | "group4" => continue,
            _ => {
                keys.insert(canonical_key(part));
                continue;
            }
        };
        mods.insert(m);
    }
    (mods, keys)
}

fn is_key(code: bool, name: &str, key: HoldKey) -> bool {
    if code {
        name == key.code().to_string()
    } else {
        key.keysyms().iter().any(|s| s.eq_ignore_ascii_case(name))
    }
}

/// XKB key code of a swallowed key on every usual keyboard.
fn swallow_code(key: SwallowKey) -> &'static str {
    match key {
        SwallowKey::Escape => "9",
        SwallowKey::Return | SwallowKey::CtrlReturn => "36",
        SwallowKey::Tab => "23",
        SwallowKey::PageUp => "112",
        SwallowKey::PageDown => "117",
    }
}

impl UserBind {
    fn of(f: &swayconf::Finding) -> Self {
        let (mods, keys) = split_combo(&f.combo);
        // The file's name, not where it is.
        let file = f.file.rsplit('/').next().unwrap_or(&f.file);
        Self {
            code: f.code,
            to_code: f.to_code,
            device: f.device.clone(),
            flags: f.flags.clone(),
            mods,
            keys,
            shown: format!("{file}, line {}: {}", f.line, f.text),
        }
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }

    /// Would sway take `b` for this bind? Then adding ours replaces it and
    /// removing ours removes it.
    fn same_signature(&self, b: &Bind) -> bool {
        self.code == b.code
            && self.device == b.device.as_deref().unwrap_or("*")
            && self.has("--inhibited")
            && self.has("--release") == b.release
            && self.flags.len() == 1 + usize::from(b.release)
            && (self.mods.clone(), self.keys.clone()) == split_combo(&b.combo)
    }

    /// Does it fire for `ours`, one of the binds for the keys `held`?
    fn is_hold(&self, ours: &str, held: &Combo) -> bool {
        let Some((key, with)) = parse_hold_combo(ours) else {
            return false;
        };
        let one_key = self.keys.len() == 1 && self.keys.iter().all(|k| is_key(self.code, k, key));
        match with {
            None => one_key && self.mods.is_empty(),
            Some(first) => {
                let as_modifier = one_key
                    && self.mods.len() == 1
                    && self.mods.iter().all(|m| modifiers(first).contains(m));
                let named = |want| self.keys.iter().any(|k| is_key(self.code, k, want));
                let as_keys = self.mods.is_empty()
                    && self.keys.len() == 2
                    && named(key)
                    && alike(first).any(|k| held.contains(&k) && named(k));
                as_modifier || as_keys
            }
        }
    }

    /// Does it fire when `key` is pressed? sway then runs it and not ours.
    fn is_swallow(&self, key: SwallowKey) -> bool {
        self.fires_for(key, swallow_combo(key))
    }

    /// `combo`: `key` with modifiers.
    fn fires_for(&self, key: SwallowKey, combo: &str) -> bool {
        let (mods, keys) = split_combo(combo);
        let key_hit = if self.code {
            self.keys.iter().eq([swallow_code(key)])
        } else {
            self.keys == keys
        };
        !self.has("--release") && self.mods == mods && key_hit
    }
}

impl UserBinds {
    /// Can one of them run when Ctrl is pressed with whatever key is where V is on
    /// a standard keyboard? A symbol is looked up in the pressing keyboard's own
    /// keymap, but `--to-code` turns it into a position of the configured layout.
    fn ctrl_v_by_position(&self) -> bool {
        const LEFT_CTRL: &str = "37";
        let v = STANDARD_V.to_string();
        self.binds.iter().any(|b| {
            let with_ctrl =
                b.mods.iter().eq(["Ctrl"].iter()) || b.mods.is_empty() && b.keys.len() > 1;
            with_ctrl
                && if b.code {
                    b.keys.iter().all(|k| *k == v || k == LEFT_CTRL) && b.keys.contains(&v)
                } else {
                    b.to_code
                }
        })
    }

    fn owns(&self, b: &Bind) -> bool {
        self.binds.iter().any(|u| u.same_signature(b))
    }
}

fn read_user_binds(sock: &Path) -> Result<UserBinds> {
    ipc::read_config(sock, |text, path, env| UserBinds {
        binds: swayconf::scan_for(text, path, env, &|_, _| true)
            .iter()
            .map(UserBind::of)
            .collect(),
        grouping_off: swayconf::grouping_off(text, path, env),
    })
}

// ------------------------------------------------------------ shared record

/// What one process may have in sway, except release binds: always at least as
/// much as is there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    devices: BTreeSet<String>,
    /// Hold combos.
    holds: BTreeSet<String>,
    /// Swallowed keys by `vk`.
    swallow: BTreeSet<String>,
    /// Watch binds may be up.
    watch: bool,
}

impl Data {
    fn hold_binds(&self, release: bool) -> impl Iterator<Item = Bind> {
        self.devices
            .iter()
            .flat_map(move |d| self.holds.iter().map(move |c| hold_bind(d, c, release)))
    }

    /// The binds that take or report keys.
    fn presses(&self) -> BTreeSet<Bind> {
        let swallow = SWALLOW_KEYS
            .into_iter()
            .filter(|k| self.swallow.contains(k.vk()));
        self.hold_binds(false)
            .chain(self.takes())
            .chain(swallow.map(swallow_bind))
            .collect()
    }

    fn takes(&self) -> impl Iterator<Item = Bind> {
        let keys = self.holds.iter().filter_map(|c| parse_hold_combo(c));
        keys.filter(|(key, _)| !key.is_modifier())
            .map(|(key, _)| take_bind(key.code()))
    }

    fn releases(&self) -> BTreeSet<Bind> {
        self.hold_binds(true).collect()
    }

    /// Every watch bind a process with these keys can have had.
    fn watch_binds(&self) -> Vec<Bind> {
        let mut held: BTreeSet<Combo> = BTreeSet::new();
        for c in &self.holds {
            match parse_hold_combo(c) {
                // Either key can have been the first one.
                Some((key, Some(first))) => {
                    held.extend(alike(first).map(|f| Combo::from([f, key])));
                }
                Some((key, None)) => drop(held.insert(Combo::from([key]))),
                None => {}
            }
        }
        let mut out = Vec::new();
        for d in &self.devices {
            for h in &held {
                out.extend(
                    stray_combos(h, &self.holds)
                        .iter()
                        .map(|c| stray_bind(d, c)),
                );
            }
        }
        for h in &held {
            out.extend(SWALLOW_KEYS.iter().flat_map(|k| held_swallow_binds(h, *k)));
        }
        out
    }

    /// Add press bind `b` to what may be there.
    fn note(&mut self, b: &Bind) {
        if let Some(d) = &b.device {
            self.devices.insert(d.clone());
            self.holds.insert(b.combo.clone());
            return;
        }
        match b.tag.split_once(' ') {
            Some((TAKE, _)) => drop(self.holds.insert(b.combo.clone())),
            Some((_, vk)) => drop(self.swallow.insert(vk.to_owned())),
            None => {}
        }
    }
}

// ------------------------------------------------------------ release binds

/// The release binds that are in this sway, of all processes that ever ran in
/// it. Read and changed only with the records' lock held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Releases {
    /// There as long as the mark is.
    there: BTreeSet<Bind>,
    /// Being added. The bind for `ticket` went in the same message, before
    /// them, so it tells whether the message was carried out.
    pending: Option<Pending>,
    /// Counts the tickets.
    next: u64,
    /// Looks at the mark without an answer (so far), by ticket: a look binds
    /// its ticket, so a later one can tell whether it was carried out.
    looks: BTreeSet<u64>,
    /// Ticket of the last answered look, to be removed.
    seen: Option<u64>,
    /// `there` may be wrong: a look was carried out and what it saw got lost, or
    /// there was no file. If the mark is in sway, only a reload helps.
    lost: bool,
}

/// Without a file nothing is known: it can have been deleted under a running
/// sway that has our binds.
impl Default for Releases {
    fn default() -> Self {
        Self {
            there: BTreeSet::new(),
            pending: None,
            next: 0,
            looks: BTreeSet::new(),
            seen: None,
            lost: true,
        }
    }
}

/// Which release binds are in sway is not known. Adding one could replace, and
/// so free, one that sway points at.
#[derive(Debug)]
struct NeedsReload;

impl std::fmt::Display for NeedsReload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Claude lost track of its key bindings in sway; reload the sway configuration to use the key again")
    }
}

impl std::error::Error for NeedsReload {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    ticket: u64,
    binds: BTreeSet<Bind>,
}

/// Binds for a keyboard that does not exist, and press binds: sway never points
/// at them, so they can be removed.
fn ticket(n: u64) -> Bind {
    hold_bind(&format!("0:0:claude-quick-write-{n}"), "255", false)
}

const RELEASES_FILE: &str = "releases";

impl Releases {
    fn read(records: &Records) -> Self {
        records
            .shared(RELEASES_FILE)
            .inspect_err(|e| super::log(format!("the list of release binds: {e:#}")))
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Bring `there` up to date. Afterwards the mark is in sway and nothing is
    /// pending.
    fn check(&mut self, sock: &Path, records: &Records) -> Result<()> {
        self.next += 1;
        let look = self.next;
        let before: Vec<u64> = self.looks.iter().copied().collect();
        self.looks.insert(look);
        records.write_shared(RELEASES_FILE, self)?;
        let mut cmds = vec![mark().remove(), mark().add(), ticket(look).add()];
        let first = cmds.len();
        cmds.extend(before.iter().map(|n| ticket(*n).remove()));
        cmds.extend(self.pending.iter().map(|p| ticket(p.ticket).remove()));
        cmds.extend(self.seen.iter().map(|n| ticket(*n).remove()));
        let said = run_all(sock, &cmds);
        if let Some(Err(Fail::Lost(e))) = said.iter().find(|r| matches!(r, Err(Fail::Lost(_)))) {
            bail!("sway did not answer: {e}");
        }
        let marked = said[0].is_ok();
        let unseen = said[first..first + before.len()].iter().any(|r| r.is_ok());
        let ticketed = said.get(first + before.len()).is_some_and(|r| r.is_ok());
        if marked {
            self.lost |= unseen;
        } else {
            // A reload took everything that was there before it.
            self.there.clear();
            self.lost = false;
        }
        // No ticket: never carried out, or before that reload.
        if let Some(p) = self.pending.take()
            && ticketed
        {
            self.there.extend(p.binds);
        }
        self.looks.clear();
        self.seen = Some(look);
        records.write_shared(RELEASES_FILE, self)?;
        if self.lost {
            return Err(NeedsReload.into());
        }
        Ok(())
    }

    /// Have `want` in sway. `Ok`: what sway refused.
    fn ensure(
        &mut self,
        sock: &Path,
        records: &Records,
        want: &BTreeSet<Bind>,
    ) -> Result<Vec<(Bind, String)>> {
        let mut refused: Vec<(Bind, String)> = Vec::new();
        // A second round only after a reload in between.
        for _ in 0..3 {
            self.check(sock, records)?;
            let binds: BTreeSet<Bind> = want
                .iter()
                .filter(|b| !self.there.contains(*b) && !refused.iter().any(|(r, _)| r == *b))
                .cloned()
                .collect();
            if binds.is_empty() {
                return Ok(refused);
            }
            self.next += 1;
            let mut cmds = vec![ticket(self.next).add()];
            cmds.extend(binds.iter().map(Bind::add));
            if cmds.iter().map(|c| c.len() + 2).sum::<usize>() > BATCH_BYTES {
                bail!("too many keyboards");
            }
            self.pending = Some(Pending {
                ticket: self.next,
                binds: binds.clone(),
            });
            records.write_shared(RELEASES_FILE, self)?;
            for (b, r) in binds
                .into_iter()
                .zip(run_all(sock, &cmds).into_iter().skip(1))
            {
                match r {
                    Ok(()) => {}
                    Err(Fail::Refused(e)) => {
                        if let Some(p) = &mut self.pending {
                            p.binds.remove(&b);
                        }
                        refused.push((b, e));
                    }
                    Err(Fail::Lost(e)) => bail!("sway did not answer: {e}"),
                }
            }
            records.write_shared(RELEASES_FILE, self)?;
        }
        bail!("sway reloads its configuration all the time")
    }
}

/// A bind for a keyboard that does not exist. It is in sway exactly as long as
/// the configuration was not reloaded, and so are the release binds.
fn mark() -> Bind {
    hold_bind("0:0:claude-quick-write-mark", "255", false)
}

/// A process ended and nobody has given its keys back (yet).
pub fn has_dead(dir: &Path) -> bool {
    records::read_all::<Data>(dir)
        .iter()
        .any(|e| !e.alive && !e.guarded)
}

pub fn record_dir(sock: &Path) -> Result<PathBuf> {
    records::dir("sway", &crate::abort::sway_instance_key(sock))
}

// ----------------------------------------------------------- many commands

/// Why a command did not work.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fail {
    /// sway answered, and the answer was no. For an unbind: it is not there.
    Refused(String),
    /// No answer: it may have been carried out, now or later.
    Lost(String),
}

/// Run many commands; one result each. After the first message without an
/// answer the rest is not sent.
fn run_all(sock: &Path, cmds: &[String]) -> Vec<std::result::Result<(), Fail>> {
    let mut out = Vec::with_capacity(cmds.len());
    let mut lost: Option<String> = None;
    let mut rest = cmds;
    while !rest.is_empty() {
        let mut bytes = 0;
        let n = rest
            .iter()
            .take_while(|c| {
                bytes += c.len() + 2;
                bytes <= BATCH_BYTES
            })
            .count()
            .max(1);
        let (chunk, later) = rest.split_at(n);
        rest = later;
        if lost.is_none() {
            match ipc::run_commands(sock, &chunk.join("; ")) {
                Ok(r) if r.len() == chunk.len() => {
                    out.extend(r.into_iter().map(|r| r.map_err(Fail::Refused)));
                    continue;
                }
                Ok(r) => lost = Some(format!("{} of {n} results", r.len())),
                Err(e) => lost = Some(format!("{e:#}")),
            }
        }
        let why = lost.clone().unwrap_or_default();
        out.extend(chunk.iter().map(|_| Err(Fail::Lost(why.clone()))));
    }
    out
}

/// Remove `binds`; those that may still be there because sway did not answer.
fn remove_all(sock: &Path, binds: &[Bind]) -> Vec<Bind> {
    let cmds: Vec<String> = binds.iter().map(Bind::remove).collect();
    binds
        .iter()
        .zip(run_all(sock, &cmds))
        .filter(|(_, r)| matches!(r, Err(Fail::Lost(_))))
        .map(|(b, _)| b.clone())
        .collect()
}

// ------------------------------------------------- after a process has ended

/// Press binds other running processes need.
fn needed(all: &[records::Entry<Data>], except: u32) -> BTreeSet<Bind> {
    all.iter()
        .filter(|e| e.alive && e.pid != except)
        .flat_map(|e| e.data.presses())
        .collect()
}

/// What of `binds` may be removed: nothing another process needs, nothing
/// that is the user's by now (after a reload with a new configuration).
fn removable(
    binds: impl IntoIterator<Item = Bind>,
    needed: &BTreeSet<Bind>,
    user: Option<&UserBinds>,
) -> Vec<Bind> {
    binds
        .into_iter()
        .filter(|b| !needed.contains(b) && !user.is_some_and(|u| u.owns(b)))
        .collect()
}

/// Give back what dead processes without a guard took.
fn clean_dead(sock: &Path, records: &Records, user: Option<&UserBinds>) -> Result<()> {
    let todo = |e: &records::Entry<Data>| !e.alive && !e.guarded;
    if !records.others::<Data>().iter().any(todo) {
        return Ok(());
    }
    let _lock = records.lock()?;
    // With this process: what it has itself is needed as well.
    let all = records.all::<Data>();
    for e in all.iter().filter(|e| todo(e)) {
        super::log(format!(
            "removing binds left by a killed process ({})",
            e.pid
        ));
        give_back(sock, &e.data, &needed(&all, e.pid), user)?;
        records.remove(e.pid);
    }
    Ok(())
}

/// Remove everything that takes or reports keys.
fn give_back(
    sock: &Path,
    data: &Data,
    needed: &BTreeSet<Bind>,
    user: Option<&UserBinds>,
) -> Result<()> {
    let mut binds: Vec<Bind> = data.presses().into_iter().collect();
    if data.watch {
        binds.extend(data.watch_binds());
    }
    if !remove_all(sock, &removable(binds, needed, user)).is_empty() {
        bail!("sway did not answer");
    }
    Ok(())
}

/// The end of process `me`, run by its guard: everything that takes or reports
/// keys goes.
pub fn finish(
    sock: &Path,
    dir: &Path,
    me: records::Process,
    guard: Option<records::Process>,
) -> Result<()> {
    let records = Records::open(dir, std::process::id(), None)?;
    let user = read_user_binds(sock).ok();
    let _lock = records.lock()?;
    let all = records.all::<Data>();
    let Some(mine) = all.iter().find(|e| e.is_for(me, guard)) else {
        return Ok(());
    };
    give_back(sock, &mine.data, &needed(&all, me.pid), user.as_ref())?;
    records.remove(me.pid);
    Ok(())
}

fn subscribe(sock: &Path) -> Result<UnixStream> {
    let mut s = ipc::connect(sock).context("connect SWAYSOCK")?;
    let events = json!([
        "binding",
        "input",
        "mode",
        "workspace",
        "window",
        "shutdown"
    ])
    .to_string();
    ipc::send(&mut s, ipc::SUBSCRIBE, events.as_bytes())?;
    let (ty, v) = ipc::recv(&mut s)?;
    if ty != ipc::SUBSCRIBE || v.get("success").and_then(Value::as_bool) != Some(true) {
        bail!("sway refused the event subscription");
    }
    s.set_read_timeout(None)?;
    Ok(s)
}

// ----------------------------------------------------------------- backend

/// What users should know, in their words.
fn notes() -> Vec<String> {
    [
        "If another key is still down when you press the Quick write key, for example while typing fast, the hold does not start. Press the key again.",
        "Clicking a mouse button while you hold the Quick write key does not cancel the dictation. Pressing any other key does.",
        "The Quick write card is not shown above fullscreen apps on sway.",
        "If the Quick write key is a function key such as F8, apps do not get that key from Computer Use either.",
        "If your screen locker is not swaylock, gtklock, waylock or hyprlock, Quick write cannot tell that the screen is locked. Let go of the key before you lock.",
        "Do not let a script or \"swaymsg reload\" reload the sway configuration while you hold the Quick write key: a fault in sway can end your session. Reloading with a keyboard shortcut is fine.",
        "After Claude is closed, sway keeps a few inactive key bindings of Claude and the window rules of the Quick write card until its configuration is reloaded. The key bindings do nothing, and the rules apply to that card only.",
    ]
    .map(str::to_owned)
    .into()
}

fn setup(grouping_off: bool) -> Vec<Setup> {
    if !grouping_off {
        return Vec::new();
    }
    vec![Setup {
        id: "sway-keyboard-grouping",
        unlocks: &["keys"],
        run: false,
        text: "Remove \"keyboard_grouping none\" from your sway configuration and reload sway. With it, the Quick write key would no longer work in your apps.".into(),
        command: None,
    }]
}

/// Way out of [`NeedsReload`].
fn reload_step() -> Setup {
    Setup {
        id: "sway-reload",
        unlocks: &["keys"],
        run: false,
        text: "Reload your sway configuration. Claude lost track of its key bindings in sway, and the Quick write key stays off until then.".into(),
        command: Some("swaymsg reload".into()),
    }
}

/// Notes and setup steps for the running sway (doctor).
pub fn hints(sock: &Path) -> (Vec<String>, Vec<Setup>) {
    let off = ipc::read_config(sock, swayconf::grouping_off).unwrap_or(false);
    (notes(), setup(off))
}

/// Can this sway be served, as far as its version tells? Read-only.
pub fn look(sock: &Path) -> Result<()> {
    let v = ipc::request(sock, GET_VERSION, "")?;
    let n = |k: &str| v.get(k).and_then(Value::as_u64);
    // Forks count their own versions from 0.
    if let (Some(1), Some(minor @ 0..8)) = (n("major"), n("minor")) {
        bail!("Quick write needs sway 1.8 or newer; this is 1.{minor}");
    }
    Ok(())
}

/// Can this sway be served? Tries the bind form on a device that does not exist.
fn check(sock: &Path) -> Result<()> {
    let probe = hold_bind("0:0:claude-quick-write-check", "255", false);
    // One message: another profile may be starting too.
    let said = run_all(sock, &[probe.add(), probe.remove()]);
    match said.into_iter().find_map(std::result::Result::err) {
        None => Ok(()),
        Some(Fail::Refused(e)) => Err(anyhow!(
            "this sway cannot bind keys the way Quick write needs (sway 1.8 or newer): {e}"
        )),
        Some(Fail::Lost(e)) => Err(anyhow!("sway did not answer: {e}")),
    }
}

pub struct Sway {
    sock: PathBuf,
    hud: HudMatch,
    records: Records,
    sub: UnixStream,
    /// What this process wants in sway.
    mine: Data,
    /// Press binds that may be in sway because of this process: one leaves this set
    /// only when sway confirmed that it is gone.
    live: BTreeSet<Bind>,
    /// The part of `live` sway never confirmed: added again when wanted.
    unsure: BTreeSet<Bind>,
    /// Release binds this process saw in sway. Only a reload removes them.
    releases: BTreeSet<Bind>,
    /// See [`NeedsReload`]: no hold key can be bound.
    needs_reload: bool,
    /// Something is not as it should be; `tick` tries again.
    dirty: bool,
    /// The keys could not be bound for want of an answer.
    failed: bool,
    /// They were not bound again after a reload: `tick` does it.
    rebind: bool,
    /// See [`Backend::bound_again`].
    news: Option<KeyReport>,
    watching: bool,
    /// Watch binds that may be up, and the taken keys with a hold's modifiers.
    watch: BTreeSet<Bind>,
    /// The hold keys that are down, while they are watched.
    held: Option<Combo>,
    /// As asked for, before refusals.
    roles: Roles,
    /// `None`: the configuration could not be read after a reload. Nothing is
    /// bound then: a bind of the user's could be hit.
    user: Option<UserBinds>,
    cleaned: Instant,
    hud_ready: bool,
    /// The card's rules are still to be added.
    hud_dirty: bool,
    released: bool,
}

const GET_VERSION: u32 = 7;
/// How often records of killed processes are looked for.
const CLEAN_EVERY: Duration = Duration::from_secs(5);

impl Sway {
    pub fn start(
        sock: PathBuf,
        hud: HudMatch,
        guard: Option<records::Process>,
        sink: RawSink,
    ) -> Result<Self> {
        check(&sock)?;
        // Subscribed before anything is bound, so nothing is missed.
        let mut sub = subscribe(&sock)?;
        let records = Records::open(&record_dir(&sock)?, std::process::id(), guard)?;
        let user = read_user_binds(&sock)?;
        if let Err(e) = clean_dead(&sock, &records, Some(&user)) {
            super::log(format!("leftovers of a killed process: {e:#}"));
        }
        // One lock from reading to writing. What an earlier `activate` of this
        // process could not remove is removed by this one.
        let lock = records.lock()?;
        let me = std::process::id();
        let left = records
            .all::<Data>()
            .into_iter()
            .find(|e| e.pid == me && e.alive)
            .map(|e| e.data)
            .unwrap_or_default();
        let mine = Data {
            watch: true,
            ..Data::default()
        };
        let live = left.presses();
        let mut both = mine.clone();
        live.iter().for_each(|b| both.note(b));
        records.write(&both)?;
        drop(lock);
        let me = Self {
            user: Some(user),
            sock,
            hud,
            records,
            sub: sub.try_clone()?,
            releases: BTreeSet::new(),
            needs_reload: false,
            dirty: !live.is_empty(),
            watch: left.watch_binds().into_iter().collect(),
            live,
            held: None,
            mine,
            unsure: BTreeSet::new(),
            failed: false,
            rebind: false,
            news: None,
            watching: false,
            roles: Roles::default(),
            cleaned: Instant::now(),
            hud_ready: false,
            hud_dirty: false,
            released: false,
        };
        std::thread::Builder::new()
            .name("sway-events".into())
            .spawn(move || {
                loop {
                    match ipc::recv(&mut sub) {
                        Ok((ty, body)) => {
                            let now = Instant::now();
                            for raw in parse_event(ty, &body) {
                                sink(raw, now);
                            }
                        }
                        Err(e) => {
                            sink(Raw::Lost(format!("sway IPC closed: {e:#}")), Instant::now());
                            return;
                        }
                    }
                }
            })?;
        Ok(me)
    }

    fn mode_is_default(&self) -> bool {
        ipc::request(&self.sock, ipc::GET_BINDING_STATE, "")
            .ok()
            .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|m| m == DEFAULT_MODE)
    }

    fn physical_keyboards(&self) -> Result<BTreeSet<String>> {
        let inputs = ipc::request(&self.sock, ipc::GET_INPUTS, "")?;
        Ok(ipc::physical_identifiers(&inputs).into_iter().collect())
    }

    /// Make sway match `self.mine`: add what is missing, remove what is not
    /// wanted. The record names a bind before it is added and until sway
    /// confirmed its removal, so a crash never leaves an unrecorded one.
    ///
    /// `fresh`: sway has none of our binds (a reload), whatever records say.
    /// `Ok`: the binds sway refused. `Err`: not everything is as wanted; the
    /// rest is retried by `tick`.
    fn sync(&mut self, fresh: bool) -> Result<Vec<(Bind, String)>> {
        self.dirty = true;
        let _lock = self.records.lock()?;
        let others = self.records.others::<Data>();
        // Still in sway, also when their owner is gone.
        let present: BTreeSet<Bind> = others
            .iter()
            .filter(|_| !fresh)
            .flat_map(|e| e.data.presses())
            .collect();
        let needed = needed(&others, std::process::id());
        let user = self.user.as_ref();
        let quoted = |b: &Bind| b.needs_default_mode();
        let want = self.mine.presses();
        let in_default = !want.iter().chain(&self.live).any(quoted) || self.mode_is_default();
        let doable = |b: &Bind| in_default || !quoted(b);

        // First: a key that is reported down must be reported up.
        let releases: BTreeSet<Bind> = self
            .mine
            .releases()
            .into_iter()
            .filter(|b| doable(b) && !user.is_none_or(|u| u.owns(b)))
            .collect();
        let mut refused = Vec::new();
        let mut stop = None;
        if fresh {
            self.releases.clear();
            self.needs_reload = false;
        }
        if !releases.is_subset(&self.releases) {
            let done = Releases::read(&self.records).ensure(&self.sock, &self.records, &releases);
            self.needs_reload = done.as_ref().is_err_and(|e| e.is::<NeedsReload>());
            match done {
                Ok(r) => {
                    refused = r;
                    let there = |b: &&Bind| refused.iter().all(|(r, _)| r != *b);
                    self.releases = releases.iter().filter(there).cloned().collect();
                }
                // Then nothing is added. What is not wanted any more still goes:
                // the apps must get their keys back.
                Err(e) => stop = Some(e),
            }
        }

        self.records.write(&self.recorded())?;

        let missing: Vec<Bind> = want
            .iter()
            .filter(|_| stop.is_none())
            .filter(|b| !self.live.contains(*b) || self.unsure.contains(*b))
            .filter(|b| doable(b) && !user.is_none_or(|u| u.owns(b)))
            .cloned()
            .collect();
        // Another process has it already.
        let (theirs, add): (Vec<Bind>, Vec<Bind>) = missing
            .into_iter()
            .partition(|b| present.contains(b) && !self.unsure.contains(b));
        self.live.extend(theirs);
        let mut lost = None;
        let cmds: Vec<String> = add.iter().map(Bind::add).collect();
        for (b, r) in add.into_iter().zip(run_all(&self.sock, &cmds)) {
            match r {
                Ok(()) => {
                    self.unsure.remove(&b);
                    self.live.insert(b);
                }
                Err(Fail::Refused(e)) => refused.push((b, e)),
                Err(Fail::Lost(e)) => {
                    lost = Some(e);
                    self.unsure.insert(b.clone());
                    self.live.insert(b);
                }
            }
        }

        let surplus: Vec<Bind> = self
            .live
            .difference(&want)
            .filter(|b| doable(b))
            .cloned()
            .collect();
        let gone = removable(surplus.iter().cloned(), &needed, user);
        let stuck: BTreeSet<Bind> = if lost.is_some() {
            gone.into_iter().collect()
        } else {
            remove_all(&self.sock, &gone).into_iter().collect()
        };
        for b in surplus.iter().filter(|b| !stuck.contains(*b)) {
            self.live.remove(b);
            self.unsure.remove(b);
        }
        self.records.write(&self.recorded())?;
        if let Some(e) = stop {
            return Err(e);
        }
        if let Some(e) = lost {
            bail!("sway did not answer: {e}");
        }
        if !stuck.is_empty() {
            bail!(
                "sway did not confirm that {} keys are free again",
                stuck.len()
            );
        }
        // Binds that wait for the default mode are not an error.
        self.dirty = self.live.difference(&want).next().is_some();
        Ok(refused)
    }

    /// Every press bind that is or may be in sway because of this process.
    fn recorded(&self) -> Data {
        let mut all = self.mine.clone();
        self.live.iter().for_each(|b| all.note(b));
        all
    }

    /// The hold combos of the roles that do not collide with a bind of the
    /// user, and why the others are refused.
    fn allowed(&self, roles: &Roles) -> (Roles, KeyReport) {
        let mut ok = Roles::default();
        let mut report = KeyReport::default();
        for (role, combo) in &roles.0 {
            let alone = Roles(BTreeMap::from([(*role, combo.clone())]));
            let why: Option<Refused> = match &self.user {
                None => Some("your sway configuration could not be read".to_owned().into()),
                Some(u) if u.grouping_off => Some(
                    "your sway configuration contains \"keyboard_grouping none\"; with it the keys you press would no longer reach your apps"
                        .to_owned()
                        .into(),
                ),
                Some(u) => hold_combos(&alone).into_iter().find_map(|c| {
                    let b = u.binds.iter().find(|b| b.is_hold(&c, combo))?;
                    let key = parse_hold_combo(&c).map_or("the key", |(k, _)| k.label());
                    Some(Refused::owned(key, "sway", &b.shown))
                }),
            };
            match why {
                Some(why) => {
                    report.refused.insert(*role, why);
                }
                None => {
                    ok.0.insert(*role, combo.clone());
                    report.bound.push(*role);
                }
            }
        }
        (ok, report)
    }

    fn bind_keys(&mut self, roles: &Roles, fresh: bool) -> KeyReport {
        let (ok, mut report) = self.allowed(roles);
        self.roles = roles.clone();
        self.failed = false;
        self.rebind = false;
        self.mine.holds = hold_combos(&ok);
        if !ok.0.is_empty() {
            match self.physical_keyboards() {
                Ok(d) => self.mine.devices.extend(d),
                Err(e) => super::log(format!("cannot list keyboards: {e:#}")),
            }
        }
        let mut busy = false;
        let failed = match self.sync(fresh) {
            Ok(refused) => refused
                .into_iter()
                .find(|(b, _)| !b.is_swallow())
                .map(|(b, e)| format!("sway refused to bind {}: {e}", b.combo)),
            Err(e) => {
                self.failed = true;
                // Another process has the lock: `tick` tries again.
                busy = e.is::<records::Busy>();
                self.rebind = busy;
                Some(format!("{e:#}"))
            }
        };
        if let Some(e) = failed.filter(|_| !report.bound.is_empty()) {
            report.fail(&e);
            self.mine.holds.clear();
            // Busy: nothing was done, and `tick` goes on.
            if !busy && let Err(e) = self.sync(fresh) {
                super::log(format!("undoing the binds: {e:#}"));
            }
        }
        report
    }

    /// Read the configuration again and bind what it allows now.
    fn reread(&mut self, fresh: bool) -> KeyReport {
        self.user = read_user_binds(&self.sock)
            .inspect_err(|e| super::log(format!("cannot read the sway config: {e:#}")))
            .ok();
        let roles = self.roles.clone();
        self.bind_keys(&roles, fresh)
    }

    /// The taken keys with the modifiers of `held`, without those the user has
    /// binds for: sway runs the user's.
    fn held_swallows(&self, held: &Combo) -> Vec<Bind> {
        let Some(user) = &self.user else {
            return Vec::new();
        };
        SWALLOW_KEYS
            .into_iter()
            .filter(|k| self.mine.swallow.contains(k.vk()))
            .flat_map(|k| held_swallow_binds(held, k).map(move |b| (k, b)))
            .filter(|(k, b)| !user.binds.iter().any(|u| u.fires_for(*k, &b.combo)))
            .map(|(_, b)| b)
            .filter(|b| !self.live.contains(b))
            .collect()
    }

    /// The taken keys changed while a hold key is down.
    fn sync_held(&mut self) -> Result<()> {
        let Some(held) = &self.held else {
            return Ok(());
        };
        let want: BTreeSet<Bind> = self.held_swallows(held).into_iter().collect();
        let is_taken = |b: &&Bind| b.device.is_none();
        let old: Vec<Bind> = self
            .watch
            .iter()
            .filter(is_taken)
            .filter(|b| !want.contains(*b) && !self.live.contains(*b))
            .cloned()
            .collect();
        let stuck = remove_all(&self.sock, &old);
        self.watch.retain(|b| b.device.is_some());
        self.watch.extend(want.iter().chain(&stuck).cloned());
        let cmds: Vec<String> = want.iter().map(Bind::add).collect();
        match run_all(&self.sock, &cmds).into_iter().find_map(|r| r.err()) {
            Some(Fail::Refused(e) | Fail::Lost(e)) => bail!("sway did not take a key: {e}"),
            None => Ok(()),
        }
    }

    /// Take the watch binds down; what sway did not confirm stays listed.
    fn drop_watch(&mut self) {
        self.watching = false;
        self.held = None;
        // Ctrl+Return can be taken in its own right.
        let binds: Vec<Bind> = self.watch.difference(&self.live).cloned().collect();
        self.watch = remove_all(&self.sock, &binds).into_iter().collect();
        self.dirty |= !self.watch.is_empty();
    }
}

impl Backend for Sway {
    fn caps(&self) -> Caps {
        Caps {
            keys: if self.needs_reload {
                "none"
            } else {
                "modifier"
            },
            stray: true,
            swallow: true,
            clipboard: false,
            hud: "managed",
            hud_over_fullscreen: false,
            window: true,
            field: false,
            hold_keys: HoldKeys::new(&super::BY_CODE),
            notes: notes(),
            setup: self
                .needs_reload
                .then(reload_step)
                .into_iter()
                .chain(setup(self.user.as_ref().is_some_and(|u| u.grouping_off)))
                .collect(),
        }
    }

    fn set_keys(&mut self, roles: &Roles) -> KeyReport {
        self.bind_keys(roles, false)
    }

    fn recheck(&mut self) -> KeyReport {
        self.reread(false)
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        self.news.take()
    }

    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()> {
        self.drop_watch();
        let quoted = self
            .mine
            .devices
            .iter()
            .any(|d| !ipc::is_safe_identifier(d));
        let default_mode = !quoted || self.mode_is_default();
        let combos = stray_combos(held, &self.mine.holds);
        let binds: Vec<Bind> = self
            .mine
            .devices
            .iter()
            .flat_map(|d| combos.iter().map(move |c| stray_bind(d, c)))
            .filter(|b| default_mode || !b.needs_default_mode())
            // sway reports the user's own binds as well: that is a stray too.
            .filter(|b| !self.user.as_ref().is_none_or(|u| u.owns(b)))
            .collect();
        let binds: Vec<Bind> = binds.into_iter().chain(self.held_swallows(held)).collect();
        let cmds: Vec<String> = binds.iter().map(Bind::add).collect();
        let failed = run_all(&self.sock, &cmds).into_iter().find_map(|r| r.err());
        self.watch = binds.into_iter().collect();
        self.watching = true;
        self.held = Some(held.clone());
        if let Some(Fail::Refused(e) | Fail::Lost(e)) = failed {
            bail!("the other keys cannot be watched: {e}");
        }
        super::check_watch_time(pressed)
    }

    fn unwatch(&mut self) {
        if !self.watch.is_empty() {
            self.drop_watch();
        }
        self.watching = false;
    }

    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        let mut ours = BTreeSet::new();
        for key in keys {
            let Some(user) = &self.user else {
                bail!("your sway configuration could not be read");
            };
            if user.binds.iter().any(|b| b.is_swallow(*key)) {
                notes.push(format!(
                    "{} is bound in your sway configuration and is left alone",
                    swallow_combo(*key)
                ));
            } else {
                ours.insert(key.vk().to_owned());
            }
        }
        if ours != self.mine.swallow || self.dirty {
            self.mine.swallow = ours;
            if let Some((b, e)) = self.sync(false)?.into_iter().find(|(b, _)| b.is_swallow()) {
                bail!("sway refused to take {}: {e}", b.combo);
            }
        }
        self.sync_held()?;
        Ok(notes)
    }

    fn hud_prepare(&mut self) -> Result<()> {
        self.hud_ready = true;
        self.hud_dirty = true;
        for rule in hud_rules(&self.hud) {
            one(&self.sock, &rule)?;
        }
        self.hud_dirty = false;
        Ok(())
    }

    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()> {
        // A window that was opened before the rules existed is still tiled.
        for what in ["floating enable", "sticky enable", "border none"] {
            one(&self.sock, &format!("[con_id={id}] {what}"))?;
        }
        one(
            &self.sock,
            &format!("[con_id={id}] move absolute position {x} px {y} px"),
        )
    }

    fn locked(&self) -> Option<bool> {
        Some(lock_program_runs(&self.sock))
    }

    fn refresh(&mut self, what: Refresh) -> Vec<String> {
        let mut problems = Vec::new();
        match what {
            Refresh::Keyboard(id) => {
                if self.mine.holds.is_empty() || !self.mine.devices.insert(id) {
                    return problems;
                }
            }
            Refresh::Retry => {
                if self.mine.presses() == self.live && !self.dirty {
                    return problems;
                }
            }
            Refresh::Reload => {
                // sway rebuilt its configuration: none of our binds exist, nor
                // those of the other processes. Each binds its own again; an
                // identical one replaces the other's.
                self.watch.clear();
                self.watching = false;
                self.held = None;
                self.needs_reload = false;
                self.live.clear();
                self.unsure.clear();
                self.releases.clear();
                if self.hud_ready
                    && let Err(e) = self.hud_prepare()
                {
                    problems.push(format!("window rules after a reload: {e:#}"));
                }
                let report = self.reread(true);
                self.rebind = self.failed;
                let keep: BTreeSet<String> = SWALLOW_KEYS
                    .into_iter()
                    .filter(|k| {
                        self.user
                            .as_ref()
                            .is_some_and(|u| !u.binds.iter().any(|b| b.is_swallow(*k)))
                    })
                    .map(|k| k.vk().to_owned())
                    .collect();
                if !self.mine.swallow.is_subset(&keep) {
                    self.mine.swallow.retain(|vk| keep.contains(vk));
                    if let Err(e) = self.sync(false) {
                        problems.push(format!("{e:#}"));
                    }
                }
                problems.extend(report.problems());
                self.news = Some(report);
                return problems;
            }
        }
        match self.sync(false) {
            Ok(refused) => problems.extend(
                refused
                    .into_iter()
                    .take(1)
                    .map(|(b, e)| format!("sway refused to bind {}: {e}", b.combo)),
            ),
            Err(e) => problems.push(format!("{e:#}")),
        }
        problems
    }

    fn set_guard(&mut self, guard: records::Process) -> Result<()> {
        let records = &mut self.records;
        let _lock = records.lock()?;
        records.set_guard(guard)
    }

    fn tick(&mut self) -> Vec<String> {
        if self.user.is_none() || self.rebind {
            self.news = Some(self.reread(false));
            self.rebind = self.failed;
        }
        if self.hud_dirty
            && let Err(e) = self.hud_prepare()
        {
            super::log(format!("the card's rules: {e:#}"));
        }
        if self.dirty {
            if !self.watching && !self.watch.is_empty() {
                self.drop_watch();
            }
            let watch_left = !self.watching && !self.watch.is_empty();
            if let Err(e) = self.sync(false) {
                super::log(format!("still to do: {e:#}"));
            }
            self.dirty |= watch_left;
        }
        if self.cleaned.elapsed() >= CLEAN_EVERY {
            self.cleaned = Instant::now();
            if let Err(e) = clean_dead(&self.sock, &self.records, self.user.as_ref()) {
                super::log(format!("leftovers of a killed process: {e:#}"));
            }
        }
        Vec::new()
    }

    fn shutdown(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.unwatch();
        let before = self.mine.clone();
        self.mine.holds.clear();
        self.mine.swallow.clear();
        // On an error the record still names everything: the guard goes on.
        match self.sync(false) {
            Ok(_) if self.watch.is_empty() => self.records.remove(std::process::id()),
            // The guard derives the watch binds from the hold keys.
            Ok(_) => {
                if let Err(e) = self.records.write(&before) {
                    super::log(format!("the record: {e:#}"));
                }
            }
            Err(e) => super::log(format!("removing binds: {e:#}")),
        }
        let _ = self.sub.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_write::hold::parse_combo;
    use crate::quick_write::proto::Role;

    const KBD: &str = "1:1:AT_Translated_Set_2_keyboard";

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .filter_map(|(r, n)| Some((*r, parse_combo(n).unwrap()?)))
                .collect(),
        )
    }

    #[test]
    fn bind_commands() {
        let down = hold_bind(KBD, "105", false);
        assert_eq!(
            down.add(),
            "mode default bindcode --input-device=1:1:AT_Translated_Set_2_keyboard --no-repeat --inhibited 105 nop claude-qw down 105"
        );
        assert_eq!(
            hold_bind(KBD, "Ctrl+62", true).add(),
            "mode default bindcode --release --input-device=1:1:AT_Translated_Set_2_keyboard --no-repeat --inhibited Ctrl+62 nop claude-qw up Ctrl+62"
        );
        assert_eq!(
            down.remove(),
            "mode default unbindcode --input-device=1:1:AT_Translated_Set_2_keyboard --no-repeat --inhibited 105"
        );
        // Swallow binds have no device: that is what makes them consume.
        assert_eq!(
            swallow_bind(SwallowKey::CtrlReturn).add(),
            "mode default bindsym --no-repeat --inhibited Ctrl+Return nop claude-qw sd ctrl-return"
        );
        assert_eq!(
            stray_bind(KBD, "Ctrl+54").add(),
            "mode default bindcode --input-device=1:1:AT_Translated_Set_2_keyboard --no-repeat --inhibited Ctrl+54 nop claude-qw stray"
        );
        // An identifier that needs quoting cannot carry the mode prefix.
        assert_eq!(
            hold_bind("1:1:a;b", "105", false).remove(),
            r#"unbindcode "--input-device=1:1:a;b" --no-repeat --inhibited 105"#
        );
    }

    #[test]
    fn combos_per_role_set() {
        let r = roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
            (Role::Card, "right-option"),
        ]);
        let got: Vec<String> = hold_combos(&r).into_iter().collect();
        assert_eq!(got, ["105", "108", "62", "Ctrl+62", "Shift+105"]);
        // Right Alt inside a pair: both modifiers it can be.
        let got: Vec<String> = hold_combos(&roles(&[(Role::Talk, "right-control+right-option")]))
            .into_iter()
            .collect();
        assert_eq!(got, ["105", "108", "Ctrl+108", "Mod1+105", "Mod5+105"]);
    }

    #[test]
    fn stray_combos_leave_our_own_alone() {
        let taken = hold_combos(&roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
        ]));
        let s = stray_combos(&Combo::from([HoldKey::RightControl]), &taken);
        assert!(s.contains(&"Ctrl+54".to_owned()));
        assert!(!s.contains(&"Ctrl+62".to_owned()), "the talk combination");
        assert!(!s.contains(&"Ctrl+105".to_owned()), "the held key itself");
        assert_eq!(s.len(), 247 - 2);
        // Without the talk role Right Shift is a key like any other.
        let s = stray_combos(&Combo::from([HoldKey::RightControl]), &BTreeSet::new());
        assert!(s.contains(&"Ctrl+62".to_owned()));
        // Right Alt: AltGr, Alt, or no modifier at all.
        let s = stray_combos(&Combo::from([HoldKey::RightOption]), &BTreeSet::new());
        for c in ["Mod5+24", "Mod1+24", "24"] {
            assert!(s.contains(&c.to_owned()), "{c}");
        }
        let s = stray_combos(
            &Combo::from([HoldKey::RightControl, HoldKey::RightShift]),
            &BTreeSet::new(),
        );
        assert!(s.contains(&"Ctrl+Shift+54".to_owned()));
    }

    #[test]
    fn binding_events() {
        let ev = |cmd: &str| {
            parse_event(
                ipc::EV_BINDING,
                &json!({"change":"run","binding":{"command":cmd,"input_code":0}}),
            )
        };
        let key = |k| vec![Raw::Key(k)];
        assert_eq!(
            ev("nop claude-qw down 105"),
            key(KeyEvent::Press {
                key: HoldKey::RightControl,
                with: None
            })
        );
        assert_eq!(
            ev("nop claude-qw down Ctrl+62"),
            key(KeyEvent::Press {
                key: HoldKey::RightShift,
                with: Some(HoldKey::RightControl)
            })
        );
        assert_eq!(
            ev("nop claude-qw down Mod1+105"),
            key(KeyEvent::Press {
                key: HoldKey::RightControl,
                with: Some(HoldKey::RightOption)
            })
        );
        assert_eq!(ev("nop claude-qw up Ctrl+62"), key(KeyEvent::Release));
        assert_eq!(ev("nop claude-qw stray"), key(KeyEvent::Stray));
        assert_eq!(
            ev("nop claude-qw sd ctrl-return"),
            [true, false].map(|down| Raw::Swallowed(SwallowKey::CtrlReturn, down))
        );
        for other in ["nop claude-cu-abort", "exec foot", "nop claude-qw down 38"] {
            assert_eq!(ev(other), vec![Raw::OtherBind], "{other}");
        }
    }

    #[test]
    fn other_events() {
        let ev = |ty, v: Value| parse_event(ty, &v);
        assert_eq!(
            ev(ipc::EV_WINDOW, json!({"change":"new","container":{"id":9}})),
            vec![Raw::Mapped, Raw::Focus]
        );
        assert_eq!(
            ev(
                ipc::EV_WINDOW,
                json!({"change":"title","container":{"id":9}})
            ),
            vec![]
        );
        assert_eq!(
            ev(ipc::EV_WORKSPACE, json!({"change":"reload"})),
            vec![Raw::Refresh(Refresh::Reload), Raw::Focus]
        );
        let input = |name: &str| json!({"change":"added","input":{"identifier":format!("0:0:{name}"),"name":name,"type":"keyboard"}});
        assert_eq!(
            ev(ipc::EV_INPUT, input("wayland-keyboard-seat0")),
            vec![Raw::Refresh(Refresh::Keyboard(
                "0:0:wayland-keyboard-seat0".into()
            ))]
        );
        // Our own paste goes through one of these: never bound.
        assert_eq!(ev(ipc::EV_INPUT, input("wlr_virtual_keyboard_v1")), vec![]);
    }

    fn user(lines: &str) -> UserBinds {
        let env = swayconf::Env::default();
        let main = Path::new("/home/u/.config/sway/config");
        UserBinds {
            binds: swayconf::scan_for(lines, Some(main), &env, &|_, _| true)
                .iter()
                .map(UserBind::of)
                .collect(),
            grouping_off: false,
        }
    }

    #[test]
    fn user_binds_that_collide() {
        let hit = |line: &str, ours: &str| {
            let u = user(&format!("{line} exec x\n"));
            assert_eq!(u.binds.len(), 1, "{line}");
            let held = Combo::from([HoldKey::RightControl, HoldKey::RightShift]);
            u.binds[0].is_hold(ours, &held)
        };
        assert!(hit("bindsym Control_R", "105"));
        assert!(hit("bindsym 0xffe4", "105"));
        assert!(hit("bindcode 105", "105"));
        assert!(hit("bindsym ISO_Level3_Shift", "108"));
        assert!(hit("bindsym alt_r", "108"));
        assert!(!hit("bindsym Mod4+Control_R", "105"));
        assert!(!hit("bindsym Control_L", "105"));
        assert!(!hit("bindcode 37", "105"));
        assert!(hit("bindsym Ctrl+Shift_R", "Ctrl+62"));
        assert!(hit("bindsym Control_R+Shift_R", "Ctrl+62"));
        assert!(!hit("bindsym Ctrl+Shift+Shift_R", "Ctrl+62"));
        assert!(!hit("bindsym Ctrl+c", "Ctrl+62"));
        assert!(!hit("bindsym Control_L+Shift_R", "Ctrl+62"), "the left one");
        assert!(hit("bindsym F8", "74") && hit("bindsym --release 0xffc5", "74"));
        assert!(hit("bindcode 74", "74") && !hit("bindsym Ctrl+F8", "74"));
        assert!(hit("bindsym XF86Tools", "191"), "F13 in most keymaps");
    }

    #[test]
    fn user_binds_on_swallowed_keys() {
        let hit = |line: &str, k| user(&format!("{line} exec x\n")).binds[0].is_swallow(k);
        assert!(
            hit("bindsym Return", SwallowKey::Return),
            "without --inhibited"
        );
        assert!(hit("bindsym --inhibited Tab", SwallowKey::Tab));
        assert!(hit("bindsym Page_Up", SwallowKey::PageUp));
        assert!(hit("bindsym 0xff56", SwallowKey::PageDown));
        assert!(hit("bindcode 9", SwallowKey::Escape));
        assert!(hit("bindsym Control+Return", SwallowKey::CtrlReturn));
        assert!(!hit("bindsym Control+Return", SwallowKey::Return));
        assert!(!hit("bindsym Mod4+Tab", SwallowKey::Tab));
        assert!(!hit("bindsym --release Tab", SwallowKey::Tab));
    }

    #[test]
    fn binds_that_go_by_the_position_of_ctrl_v() {
        for none in [
            "",
            "bindsym Ctrl+v exec x",
            "bindsym Ctrl+k exec x",
            "bindcode 55 exec x",
            "bindcode Ctrl+54 exec x",
            "bindcode Mod4+Ctrl+55 exec x",
            "bindsym --to-code Mod4+v exec x",
            "bindsym --to-code F9 exec x",
        ] {
            assert!(!user(none).ctrl_v_by_position(), "{none}");
        }
        for some in [
            "bindcode Ctrl+55 exec x",
            "bindcode 37+55 exec x",
            "bindsym --to-code Ctrl+k exec x",
            // sway keeps both, on Dvorak and US for different keys.
            "bindsym --to-code Ctrl+k exec x\nbindsym Ctrl+k exec y",
            "bindcode Group1+Ctrl+55 exec x",
        ] {
            assert!(user(some).ctrl_v_by_position(), "{some}");
        }
    }

    #[test]
    fn signatures_sway_cannot_tell_apart() {
        let u = user(&format!(
            "bindsym --inhibited Page_Up exec a\nbindsym --release --inhibited Tab exec b\nbindcode --input-device={KBD} --inhibited Ctrl+54 exec c\nbindsym Escape exec d\n"
        ));
        assert!(u.owns(&swallow_bind(SwallowKey::PageUp)));
        assert!(!u.owns(&swallow_bind(SwallowKey::Tab)));
        assert!(u.owns(&stray_bind(KBD, "Ctrl+54")));
        assert!(!u.owns(&stray_bind("other", "Ctrl+54")));
        assert!(!u.owns(&swallow_bind(SwallowKey::Escape)), "no --inhibited");
        // Cleaning up after a dead process leaves the user's alone.
        let mine = swallow_bind(SwallowKey::Escape);
        let theirs = stray_bind(KBD, "Ctrl+54");
        let left = removable([mine.clone(), theirs], &BTreeSet::new(), Some(&u));
        assert_eq!(left, [mine]);
    }

    #[test]
    fn the_active_layout() {
        let kb = |n: u64| json!({"type": "keyboard", "identifier": format!("1:{n}:k"), "xkb_active_layout_index": n});
        assert_eq!(
            active_layout(&json!([kb(1), kb(1), {"type": "pointer"}])),
            Some(1)
        );
        assert_eq!(active_layout(&json!([kb(0), kb(1)])), None);
        assert_eq!(
            active_layout(&json!([{"type": "keyboard", "identifier": "1:1:k"}])),
            None
        );
        assert_eq!(active_layout(&json!([])), None);
    }

    #[test]
    fn texts_for_users() {
        let u = user("\nbindsym Control_R exec x\n");
        assert_eq!(u.binds[0].shown, "config, line 2: bindsym Control_R exec x");
        assert!(notes().iter().all(|n| n.ends_with('.')));
        assert!(setup(false).is_empty());
        assert_eq!(setup(true).len(), 1);
    }

    #[test]
    fn rules_match_only_the_hud() {
        let rules = hud_rules(&HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        });
        assert_eq!(
            rules[0],
            r#"no_focus [app_id="^com\.anthropic\.Claude$" title="^Claude Quick write$"]"#
        );
        assert_eq!(rules.len(), 8);
        assert!(
            rules
                .iter()
                .all(|r| !r.contains(',') && r.contains("title=")),
            "one command per rule, always bound to the title"
        );
    }

    #[test]
    fn records_list_every_bind() {
        let one = |s: &str| BTreeSet::from([s.to_owned()]);
        let r = Data {
            devices: one(KBD),
            holds: one("105"),
            swallow: one("escape"),
            watch: true,
        };
        let binds = r.presses();
        assert_eq!(binds.len(), 2);
        assert!(binds.contains(&hold_bind(KBD, "105", false)));
        assert!(binds.contains(&swallow_bind(SwallowKey::Escape)));
        assert!(r.releases().contains(&hold_bind(KBD, "105", true)));
        assert!(r.watch_binds().contains(&stray_bind(KBD, "Ctrl+54")));
        // Noting binds one by one gives a record that lists them all.
        let mut again = Data::default();
        binds.iter().for_each(|b| again.note(b));
        assert_eq!(again.presses(), binds);
        let back: Data = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn tree() {
        let t = json!({"type":"root","id":1,"nodes":[{"type":"output","id":2,"name":"DP-1","scale":1.5,
          "rect":{"x":0,"y":0,"width":1280,"height":720},"nodes":[
          {"type":"workspace","id":3,"rect":{"x":0,"y":30,"width":1280,"height":690},"nodes":[
            {"type":"con","id":4,"name":"Doc","app_id":"org.xfce.mousepad","pid":42,"shell":"xdg_shell","focused":true,
             "rect":{"x":0,"y":30,"width":640,"height":690},"window_rect":{"x":2,"y":0,"width":636,"height":688},"nodes":[]},
            {"type":"con","id":8,"layout":"splitv","focused":false,"nodes":[]}],
           "floating_nodes":[
            {"type":"floating_con","id":5,"name":"x","app_id":null,"pid":43,"shell":"xwayland",
             "window_properties":{"class":"XTerm","instance":"xterm"},
             "rect":{"x":10,"y":40,"width":100,"height":50},"nodes":[]}]}]}]});
        let (wins, focused) = parse_tree(&t);
        assert_eq!(focused, Some(4));
        assert_eq!(wins.len(), 2, "split containers are no windows");
        let w = &wins[0];
        assert_eq!((w.id, w.pid, w.scale), (4, Some(42), 1.5));
        assert_eq!(w.workarea.unwrap().y, 30);
        assert_eq!(w.content.unwrap().x, 2);
        assert_eq!(wins[1].app_id, "XTerm");
        assert_eq!(wins[1].instance.as_deref(), Some("xterm"));
    }

    #[test]
    fn a_function_key_is_taken() {
        let r = roles(&[(Role::Dictate, "f8")]);
        let mut d = Data {
            devices: BTreeSet::from([KBD.to_owned()]),
            holds: hold_combos(&r),
            ..Data::default()
        };
        let take = take_bind(74);
        assert_eq!(
            take.add(),
            "mode default bindcode --no-repeat --inhibited 74 nop claude-qw take 74"
        );
        // Reported by the keyboard's own bind only.
        assert_eq!(parse_command("nop claude-qw take 74"), Some(vec![]));
        assert_eq!(
            d.presses(),
            BTreeSet::from([hold_bind(KBD, "74", false), take.clone()])
        );
        assert!(!d.releases().contains(&take), "nothing in the group pass");
        // Other keys carry no modifier because of it.
        let s = stray_combos(&Combo::from([HoldKey::F(8)]), &d.holds);
        assert!(s.contains(&"54".to_owned()) && s.contains(&"37".to_owned()));
        assert!(!s.contains(&"74".to_owned()));
        assert_eq!(s.len(), 247 - 1);
        // A record from single binds, as after a lost answer.
        let mut again = Data::default();
        d.presses().iter().for_each(|b| again.note(b));
        assert_eq!(again.presses(), d.presses());
        assert!(again.swallow.is_empty());
        // Right Ctrl gives nothing away.
        d.holds = hold_combos(&roles(&[(Role::Dictate, "left-control")]));
        assert_eq!(d.presses().len(), 1);
    }

    #[test]
    fn the_record_covers_pairs_with_left_keys() {
        for name in ["left-control+right-shift", "right-control+left-shift"] {
            let r = roles(&[(Role::Talk, name)]);
            let d = Data {
                devices: BTreeSet::from([KBD.to_owned()]),
                holds: hold_combos(&r),
                ..Data::default()
            };
            let known: BTreeSet<Bind> = d.watch_binds().into_iter().collect();
            for combo in r.0.values() {
                for c in stray_combos(combo, &d.holds) {
                    assert!(known.contains(&stray_bind(KBD, &c)), "{name}: {c}");
                }
            }
        }
    }
}
