//! Quick write on Umbriel, over its IPC socket (one JSON object per line).
//! Measured on 1.1.0 and on its main branch of 2026-12-22.
//!
//! **Binds.** `config-set` puts a value over the configuration file in memory:
//! the file is not touched, and the value outlives a reload. A bind reports by
//! entering a submap and leaving it in the same step (`action = "submap
//! claude-qw-..."`, `submap = "reset"`): subscribers get the name, in order, and
//! no other bind is ever suspended. (`spawn` would need a process per key.)
//!
//! **Hold keys.** One bind per key with a press and a release action. Umbriel
//! always withholds a bound key from the application, but not the modifier state
//! that comes with it, so Right Ctrl + C, AltGr + Q and Right Shift + D work as
//! before, in X11 applications too. What an application no longer sees is the
//! press of the key on its own. Binds go by key symbol, not by key or
//! keyboard, so a symbol that a second key has too is not used
//! ([`super::key_names`]). The release is reported whatever was pressed in
//! between.
//!
//! **Other keys.** A bind would take them away, so they are noticed another way
//! ([`super::strays`]).
//!
//! **Swallowed keys** are binds as well. AltGr is a modifier Umbriel cannot name
//! in a bind, so nothing is taken while AltGr is down.
//!
//! **HUD.** One window rule. The rule list can only be replaced as a whole, so
//! ours is a copy of the user's rules with ours at the end, marked by a title
//! pattern that matches nothing. The user's part is taken again when the
//! configuration files change, and the list goes back on exit.
//!
//! Every value is refused by Umbriel as a whole when it causes a new
//! configuration warning, and each change makes it read the files again (8 ms).
//!
//! Several Claude profiles share the binds, which name keys and no process
//! ([`records`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::backend::{Backend, HudMatch, KeyReport, Raw, RawSink, Refresh, Win, Windows};
use super::hold::{self, Combo, HoldKey, KeyEvent, Modifier, Roles};
use super::key_names::{self, Names};
use super::lockers;
use super::proto::{Caps, HoldKeys, Refused, Role, Setup, SwallowKey};
use super::records::{self, Records};
use super::strays::Strays;
use super::sway::canonical_key;
use crate::output::Rect;

/// Submap names of ours begin with it. No bind is ever inside such a submap.
const MARKER: &str = "claude-qw-";
/// The second title pattern of our window rule.
const RULE_MARK: &str = "^claude-qw-rule$";
/// Largest reply that is read.
const MAX_REPLY: u64 = 16 << 20;
/// How often the configuration is compared: Umbriel does not report changes.
const VERIFY_EVERY: Duration = Duration::from_secs(5);

// --------------------------------------------------------------------- IPC

/// Why a request did not work.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fail {
    /// Umbriel answered, and the answer was no.
    Refused(String),
    /// No answer: it may have been carried out.
    Lost(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Refused(e) => write!(f, "Umbriel: {e}"),
            Fail::Lost(e) => write!(f, "Umbriel does not answer: {e}"),
        }
    }
}

impl std::error::Error for Fail {}

type Answer<T = Value> = std::result::Result<T, Fail>;

fn exchange(sock: &Path, request: &Value) -> std::io::Result<String> {
    use std::io::Read;
    let mut s = crate::ax::connect(sock)?;
    s.write_all(format!("{request}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(s.take(MAX_REPLY)).read_line(&mut line)?;
    Ok(line)
}

fn ask(sock: &Path, request: &Value) -> Answer {
    let line = exchange(sock, request).map_err(|e| Fail::Lost(e.to_string()))?;
    let mut v: Value =
        serde_json::from_str(&line).map_err(|_| Fail::Lost("an incomplete reply".into()))?;
    if let Some(e) = v.get("err") {
        let e = e.as_str().unwrap_or("an error");
        return Err(Fail::Refused(format!("{e:.300}")));
    }
    match v.get_mut("ok") {
        Some(v) => Ok(v.take()),
        None => Err(Fail::Lost("an unknown reply".into())),
    }
}

fn query(sock: &Path, cmd: &str) -> Answer {
    ask(sock, &json!({ "cmd": cmd }))
}

/// A configuration value and whether it is a run-time one. A key that is
/// nowhere set is `null`.
fn config_get(sock: &Path, key: &str) -> Answer<(Value, bool)> {
    match ask(sock, &json!({"cmd": "config-get", "args": [key]})) {
        Ok(mut v) => {
            let own = v.get("override").and_then(Value::as_bool).unwrap_or(false);
            Ok((v.get_mut("value").map_or(Value::Null, Value::take), own))
        }
        Err(Fail::Refused(e)) if e.starts_with("unknown config key") => Ok((Value::Null, false)),
        Err(e) => Err(e),
    }
}

fn config_set(sock: &Path, key: &str, value: &Value) -> Answer<()> {
    let args = [key.to_owned(), toml(value)];
    ask(sock, &json!({"cmd": "config-set", "args": args})).map(drop)
}

/// `Ok` also when there was no run-time value.
fn config_unset(sock: &Path, key: &str) -> Answer<()> {
    match ask(sock, &json!({"cmd": "config-unset", "args": [key]})) {
        Err(Fail::Refused(e)) if e.starts_with("no runtime override") => Ok(()),
        r => r.map(drop),
    }
}

fn action(sock: &Path, mut request: Value) -> Answer<()> {
    request["cmd"] = "action".into();
    ask(sock, &request).map(drop)
}

/// JSON as one TOML value on one line. TOML's basic strings take every escape
/// that serde_json writes.
fn toml(v: &Value) -> String {
    match v {
        Value::Array(a) => format!("[{}]", a.iter().map(toml).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => {
            let entries: Vec<String> = o
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| format!("{} = {}", Value::from(k.as_str()), toml(v)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        v => v.to_string(),
    }
}

// ------------------------------------------------------------------- binds

/// Our binds: chord -> what it reports. The chords have a spelling nobody
/// writes, so a key of ours in the configuration is never one of the user's.
type Binds = BTreeMap<String, String>;

fn modifier(key: Modifier) -> &'static str {
    match key {
        Modifier::Control => "cTRL",
        Modifier::Shift => "sHIFT",
        Modifier::Option => "aLT",
    }
}

/// `cTRL+aLT+` for the modifiers among `keys`.
fn prefix<'a>(keys: impl IntoIterator<Item = &'a HoldKey>) -> String {
    let mods = keys.into_iter().filter_map(|k| k.modifier());
    mods.map(|m| format!("{}+", modifier(m))).collect()
}

/// A spelling of the symbol that nobody writes. Of F1 to F12 there is only the
/// number: people write both `F8` and `f8`.
fn odd_spelling(symbol: &str) -> String {
    let (first, rest) = symbol.split_at(1);
    match rest.parse::<u32>() {
        Ok(n @ 1..=12) if first == "F" => format!("0xFf{:02X}", 0xbd + n),
        _ => first.to_lowercase() + &rest.to_uppercase(),
    }
}

/// `names`: what the keys are called in the keymap. Right Alt is
/// `ISO_Level3_Shift` where it is AltGr.
fn hold_binds(roles: &Roles, names: &Names) -> Binds {
    let symbols = |key: HoldKey| {
        let all = names.get(&key).into_iter().flatten();
        all.map(|(name, _)| odd_spelling(name))
    };
    let mut out = Binds::new();
    for key in roles.keys() {
        for s in symbols(key) {
            out.insert(s, key.code().to_string());
        }
    }
    for (first, second) in roles.pairs() {
        for s in symbols(second) {
            out.insert(
                format!("{}{s}", prefix([&first])),
                format!("{}+{}", first.code(), second.code()),
            );
        }
    }
    out
}

const SWALLOW_KEYS: [SwallowKey; 6] = [
    SwallowKey::Escape,
    SwallowKey::Return,
    SwallowKey::CtrlReturn,
    SwallowKey::Tab,
    SwallowKey::PageUp,
    SwallowKey::PageDown,
];

fn swallow_chord(key: SwallowKey) -> &'static str {
    match key {
        SwallowKey::Escape => "eSCAPE",
        SwallowKey::Return => "rETURN",
        SwallowKey::CtrlReturn => "cTRL+rETURN",
        SwallowKey::Tab => "tAB",
        SwallowKey::PageUp => "pRIOR",
        SwallowKey::PageDown => "nEXT",
    }
}

/// Binds that take `keys`, also with the modifiers of `held` (they are down
/// because the hold keys are).
fn swallow_binds(keys: &BTreeSet<SwallowKey>, held: Option<&Combo>) -> Binds {
    let mut out = Binds::new();
    for key in keys {
        out.insert(swallow_chord(*key).to_owned(), key.vk().to_owned());
        if let Some(held) = held.filter(|_| *key != SwallowKey::CtrlReturn) {
            let mods = prefix(held);
            // Whether that Ctrl belongs to Return is decided later.
            let key = match (*key, mods == "cTRL+") {
                (SwallowKey::Return, true) => SwallowKey::CtrlReturn,
                (k, _) => k,
            };
            out.insert(
                format!("{mods}{}", swallow_chord(key).trim_start_matches("cTRL+")),
                key.vk().to_owned(),
            );
        }
    }
    out
}

fn bind_value(tag: &str) -> Value {
    json!({
        "action": format!("submap {MARKER}d-{tag}"),
        "release": format!("submap {MARKER}u-{tag}"),
        "submap": "reset",
        "repeat": false,
    })
}

/// Is this entry of `[keybinds]` ours?
fn is_ours(value: &Value) -> bool {
    value
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|a| a.starts_with(&format!("submap {MARKER}")))
}

/// The name of a submap that was entered, as an event of ours.
fn parse_submap(name: &str) -> Option<Raw> {
    let (edge, tag) = name.strip_prefix(MARKER)?.split_once('-')?;
    let down = match edge {
        "d" => true,
        "u" => false,
        _ => return None,
    };
    if let Some(key) = SWALLOW_KEYS.into_iter().find(|k| k.vk() == tag) {
        return Some(Raw::Swallowed(key, down));
    }
    let key = |s: &str| HoldKey::from_code(s.parse().ok()?);
    let (with, key) = match tag.split_once('+') {
        Some((first, second)) => (Some(key(first)?), key(second)?),
        None => (None, key(tag)?),
    };
    Some(Raw::Key(if down {
        KeyEvent::Press { key, with }
    } else {
        KeyEvent::Release
    }))
}

// ---------------------------------------------------- the user's own binds

const SHIFT: u8 = 1;
const CTRL: u8 = 2;
const ALT: u8 = 4;
const SUPER: u8 = 8;

/// `None` for the key: the modifiers alone.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chord {
    mods: u8,
    key: Option<String>,
}

/// `Mod+Shift+x`. `mod_key`: what `Mod` stands for. `None` inside a submap,
/// where our keys do nothing.
fn parse_chord(text: &str, mod_key: u8) -> Option<Chord> {
    if text.starts_with("submap[") {
        return None;
    }
    let bit = |t: &str| match t.to_ascii_lowercase().as_str() {
        "mod" => Some(mod_key),
        "shift" => Some(SHIFT),
        "ctrl" | "control" => Some(CTRL),
        "alt" => Some(ALT),
        "super" | "logo" | "win" => Some(SUPER),
        _ => None,
    };
    let mut mods = 0;
    let mut parts = text.split('+').peekable();
    while let Some(part) = parts.next() {
        match bit(part) {
            Some(b) => mods |= b,
            None if parts.peek().is_none() => {
                return Some(Chord {
                    mods,
                    key: Some(canonical_key(part)),
                });
            }
            None => return None,
        }
    }
    Some(Chord { mods, key: None })
}

/// Binds that are there without being in the configuration, as far as they
/// can meet ours.
const BUILT_IN: [&str; 3] = ["Mod+Escape", "Alt+Tab", "Alt+Shift+Tab"];

/// What the user does with keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UserBinds(Vec<(Chord, String)>);

impl UserBinds {
    /// `mods`: everything `Mod` can stand for.
    fn parse(keybinds: &Value, mods: &[u8]) -> Self {
        let theirs = keybinds
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, v)| !is_ours(v) && v.as_str() != Some("unbind"))
            .map(|(k, _)| k.as_str());
        let mut out = Vec::new();
        for text in theirs.chain(BUILT_IN) {
            for m in mods {
                if let Some(c) = parse_chord(text, *m) {
                    out.push((c, text.to_owned()));
                }
            }
        }
        Self(out)
    }

    fn read(sock: &Path) -> Answer<Self> {
        let mods: &[u8] = match config_get(sock, "general.mod_key")?.0.as_str() {
            Some(name) => match name.to_ascii_lowercase().as_str() {
                "alt" => &[ALT],
                "control" | "ctrl" => &[CTRL],
                "shift" => &[SHIFT],
                _ => &[SUPER],
            },
            // Alt when Umbriel runs inside another desktop.
            None => &[SUPER, ALT],
        };
        Ok(Self::parse(&config_get(sock, "keybinds")?.0, mods))
    }

    /// The user's bind for the same keys as `ours`.
    fn same(&self, ours: &str) -> Option<&str> {
        let ours = parse_chord(ours, 0)?;
        self.0.iter().find(|(c, _)| *c == ours).map(|(_, t)| &**t)
    }

    /// A bind of the modifier alone, which would stop working for this key.
    fn alone(&self, key: HoldKey) -> Option<&str> {
        let mods = match key.modifier()? {
            Modifier::Control => CTRL,
            Modifier::Shift => SHIFT,
            Modifier::Option => ALT,
        };
        let want = Chord { mods, key: None };
        self.0.iter().find(|(c, _)| *c == want).map(|(_, t)| &**t)
    }
}

// ----------------------------------------------------------------- windows

/// Umbriel's window id is a random 128-bit number in hexadecimal digits, also
/// the window's `ext_foreign_toplevel` identifier. The first 52 bits of it.
fn window_id(identifier: &str) -> Option<u64> {
    let head = identifier.get(..13)?;
    u64::from_str_radix(head, 16).ok().filter(|n| *n != 0)
}

fn int(v: &Value, k: &str) -> Option<i32> {
    v.get(k)?.as_i64()?.try_into().ok()
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn flag(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

/// Usable area in global logical px, and scale.
#[derive(Debug, Clone, PartialEq)]
struct Output {
    name: String,
    /// The pointer is on it.
    focused: bool,
    area: Option<Rect>,
    scale: f64,
}

fn parse_outputs(v: &Value) -> Vec<Output> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter(|o| flag(o, "enabled"))
        .map(|o| Output {
            name: text(o, "name").to_owned(),
            focused: flag(o, "focused"),
            area: o.get("usable_area").and_then(|a| {
                let r = Rect {
                    x: int(a, "x")?,
                    y: int(a, "y")?,
                    width: int(a, "width")?,
                    height: int(a, "height")?,
                };
                (r.width > 0 && r.height > 0).then_some(r)
            }),
            scale: o
                .get("scale")
                .and_then(Value::as_f64)
                .filter(|s| *s > 0.0)
                .unwrap_or(1.0),
        })
        .collect()
}

/// A window and Umbriel's name for it.
fn parse_window(w: &Value, outputs: &[Output]) -> Option<(String, Win)> {
    let identifier = text(w, "id");
    let output = outputs.iter().find(|o| o.name == text(w, "output"));
    let rect = Rect {
        x: int(w, "x").unwrap_or(0),
        y: int(w, "y").unwrap_or(0),
        width: int(w, "w").unwrap_or(0),
        height: int(w, "h").unwrap_or(0),
    };
    let rect = (rect.width > 0 && rect.height > 0).then_some(rect);
    let win = Win {
        id: window_id(identifier)?,
        // -1: not known.
        pid: w
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0),
        app_id: text(w, "app_id").to_owned(),
        instance: None,
        title: text(w, "title").to_owned(),
        rect,
        content: rect,
        scale: output.map_or(1.0, |o| o.scale),
        workarea: output.and_then(|o| o.area),
    };
    Some((identifier.to_owned(), win))
}

struct UmbrielWindows {
    sock: PathBuf,
}

/// Every window, and the one that has the keyboard.
type Listing = (Vec<(String, Win)>, Option<u64>);

impl UmbrielWindows {
    fn read(&self) -> Answer<Listing> {
        let outputs = parse_outputs(&query(&self.sock, "outputs")?);
        let windows = query(&self.sock, "windows")?;
        let all = windows.as_array().into_iter().flatten();
        let active = all.clone().find(|w| flag(w, "active"));
        let active = active.and_then(|w| window_id(text(w, "id")));
        Ok((
            all.filter_map(|w| parse_window(w, &outputs)).collect(),
            active,
        ))
    }

    fn identifier(&self, id: u64) -> Result<String> {
        self.read()?
            .0
            .into_iter()
            .find(|(_, w)| w.id == id)
            .map(|(i, _)| i)
            .ok_or_else(|| anyhow!("no window {id}"))
    }
}

impl Windows for UmbrielWindows {
    /// No window is active while the session is locked. A launcher takes the
    /// keyboard and leaves the window active.
    fn focused(&self) -> Result<Option<Win>> {
        let layers = query(&self.sock, "layers")?;
        if layers
            .as_array()
            .into_iter()
            .flatten()
            .any(|l| flag(l, "focused"))
        {
            return Ok(None);
        }
        let (all, active) = self.read()?;
        Ok(all
            .into_iter()
            .map(|(_, w)| w)
            .find(|w| Some(w.id) == active))
    }

    fn list(&self) -> Result<Vec<Win>> {
        Ok(self.read()?.0.into_iter().map(|(_, w)| w).collect())
    }

    fn focus(&self, id: u64) -> Result<()> {
        let window = self.identifier(id)?;
        let focus = json!({"action": "window-focus", "window": window});
        Ok(action(&self.sock, focus)?)
    }

    fn pointer_area(&self) -> Option<(Rect, f64)> {
        let outputs = parse_outputs(&query(&self.sock, "outputs").ok()?);
        let o = outputs.into_iter().find(|o| o.focused)?;
        Some((o.area?, o.scale))
    }

    fn locked(&self) -> Option<bool> {
        locked(&self.sock)
    }

    fn position_layout(&self) -> Option<usize> {
        let v = query(&self.sock, "keyboard-layouts").ok()?;
        v.get("current_index")?.as_u64()?.try_into().ok()
    }
}

pub fn windows(sock: &Path) -> Arc<dyn Windows> {
    Arc::new(UmbrielWindows {
        sock: sock.to_owned(),
    })
}

// -------------------------------------------------------------------- lock

/// Umbriel's IPC does not tell. After 1.1.0 it reports the lock to logind (not
/// when it runs inside another desktop); a running lock program is a sign too.
fn locked(sock: &Path) -> Option<bool> {
    if lockers::running(&lockers::ANY, "UMBRIEL_SOCKET", sock) {
        return Some(true);
    }
    lockers::logind_hint()
}

// ------------------------------------------------------------ window rules

/// Later rules win, so the user's general rules do not dress the card up.
fn hud_rule(hud: &HudMatch) -> Value {
    json!({
        "match": {
            "app_id": hud.app_id_regex(),
            "title": [hud.title_regex(), RULE_MARK],
        },
        "default_floating": true,
        "default_pinned": true,
        "default_focused": false,
        "default_position": {"x": 0, "y": 0, "anchor": "bottom"},
        "focus_on_activate": false,
        "title_bar": "off",
        "border_width": 0,
        "corner_radius": 0,
        "shadow": false,
        "blur": false,
        "opacity": 1.0,
    })
}

fn is_our_rule(rule: &Value) -> bool {
    rule.pointer("/match/title")
        .and_then(Value::as_array)
        .is_some_and(|t| t.iter().any(|p| p.as_str() == Some(RULE_MARK)))
}

/// Beside the records: the run-time rules the user had before ours, if any.
const RULES_FILE: &str = "rules";

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct UserRules(Option<Vec<Value>>);

/// Have exactly the rules `ours` beside the user's. Call with the lock held.
/// `again`: the configuration files may say something else by now.
fn apply_rules(sock: &Path, records: &Records, ours: &[Value], again: bool) -> Result<()> {
    const KEY: &str = "window_rule";
    let read = || -> Answer<(Vec<Value>, Vec<Value>, bool)> {
        let (list, own) = config_get(sock, KEY)?;
        let list = match list {
            Value::Array(a) => a,
            _ => Vec::new(),
        };
        let (ours, users) = list.into_iter().partition(is_our_rule);
        Ok((ours, users, own))
    };
    let (mut there, mut users, own) = read()?;
    let mut saved: UserRules = records
        .shared(RULES_FILE)
        .ok()
        .flatten()
        .unwrap_or_default();
    if there.is_empty() {
        saved = UserRules(own.then(|| users.clone()));
        if ours.is_empty() {
            return Ok(());
        }
        records.write_shared(RULES_FILE, &saved)?;
    } else if again && saved.0.is_none() {
        // What the files say can only be seen without the run-time value.
        config_unset(sock, KEY)?;
        (there, users, _) = read()?;
    }
    if there == ours {
        return Ok(());
    }
    if !ours.is_empty() {
        users.extend_from_slice(ours);
        return Ok(config_set(sock, KEY, &users.into())?);
    }
    match saved.0 {
        Some(mine) => config_set(sock, KEY, &mine.into())?,
        None => config_unset(sock, KEY)?,
    }
    Ok(())
}

/// Names, targets, times and sizes of Umbriel's configuration files.
type Stamp = BTreeMap<PathBuf, (Option<PathBuf>, Option<SystemTime>, u64)>;

/// The directory of the usual configuration and of the one it was started with.
fn config_dirs(sock: &Path) -> Vec<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let usual = var("XDG_CONFIG_HOME")
        .or_else(|| Some(var("HOME")?.join(".config")))
        .map(|p| p.join("umbriel"));
    let started_with = || {
        let s = crate::ax::connect(sock).ok()?;
        let pid = crate::abort::sway::peer_pid(&s)?;
        let args = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut args = args.split(|b| *b == 0);
        args.find(|a| *a == b"-c")?;
        let path = Path::new(std::ffi::OsStr::from_bytes(args.next()?));
        path.is_absolute()
            .then(|| path.parent().map(Path::to_owned))?
    };
    usual.into_iter().chain(started_with()).collect()
}

fn stamp(dirs: &[PathBuf]) -> Stamp {
    /// More than anybody has.
    const FILES: usize = 500;
    let mut out = Stamp::new();
    let mut todo = dirs.to_vec();
    // Links can go in circles.
    let mut seen = BTreeSet::new();
    while let Some(dir) = todo.pop() {
        if !dir.canonicalize().is_ok_and(|d| seen.insert(d)) {
            continue;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            if out.len() >= FILES {
                return out;
            }
            if path.is_dir() {
                todo.push(path);
            } else if path.extension().is_some_and(|x| x == "toml") {
                let meta = std::fs::metadata(&path).ok();
                let time = meta.as_ref().and_then(|m| m.modified().ok());
                let target = path.canonicalize().ok();
                out.insert(path, (target, time, meta.map_or(0, |m| m.len())));
            }
        }
    }
    out
}

// ----------------------------------------------------------------- records

/// What one process may have in Umbriel: always at least as much as is there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    binds: Binds,
    rule: Option<Value>,
}

/// A process ended and nobody has given its keys back (yet).
pub fn has_dead(dir: &Path) -> bool {
    records::read_all::<Data>(dir)
        .iter()
        .any(|e| !e.alive && !e.guarded)
}

pub fn record_dir(sock: &Path) -> Result<PathBuf> {
    records::dir("umbriel", &crate::abort::sway_instance_key(sock))
}

fn unset_bind(sock: &Path, chord: &str) -> Answer<()> {
    config_unset(sock, &format!("keybinds.{}", Value::from(chord)))
}

/// Remove what `gone` had and no other running process needs. Call with the
/// lock held.
fn give_back(sock: &Path, records: &Records, gone: &records::Entry<Data>) -> Result<()> {
    let others: Vec<Data> = records
        .all::<Data>()
        .into_iter()
        .filter(|e| e.pid != gone.pid && e.alive)
        .map(|e| e.data)
        .collect();
    for chord in gone.data.binds.keys() {
        if !others.iter().any(|d| d.binds.contains_key(chord)) {
            unset_bind(sock, chord)?;
        }
    }
    if gone.data.rule.is_some() {
        apply_rules(sock, records, &rules_of(others.iter()), false)?;
    }
    records.remove(gone.pid);
    Ok(())
}

/// The rules of all processes, each once.
fn rules_of<'a>(all: impl Iterator<Item = &'a Data>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for r in all.filter_map(|d| d.rule.as_ref()) {
        if !out.contains(r) {
            out.push(r.clone());
        }
    }
    out
}

/// Give back what dead processes without a guard took.
fn clean_dead(sock: &Path, records: &Records) -> Result<()> {
    let todo = |e: &records::Entry<Data>| !e.alive && !e.guarded;
    if !records.others::<Data>().iter().any(todo) {
        return Ok(());
    }
    let _lock = records.lock()?;
    for e in records.others::<Data>().iter().filter(|e| todo(e)) {
        super::log(format!(
            "removing binds left by a killed process ({})",
            e.pid
        ));
        give_back(sock, records, e)?;
    }
    Ok(())
}

/// The end of process `me`, run by its guard.
pub fn finish(
    sock: &Path,
    dir: &Path,
    me: records::Process,
    guard: Option<records::Process>,
) -> Result<()> {
    let records = Records::open(dir, std::process::id(), None)?;
    let _lock = records.lock()?;
    match records.all::<Data>().iter().find(|e| e.is_for(me, guard)) {
        Some(mine) => give_back(sock, &records, mine),
        None => Ok(()),
    }
}

// ------------------------------------------------------------------ events

fn subscribe(sock: &Path) -> Result<UnixStream> {
    let mut s = crate::ax::connect(sock)?;
    let events = ["submap", "windows", "layers", "keyboard_layout"];
    let request = json!({"cmd": "subscribe", "events": events});
    s.write_all(format!("{request}\n").as_bytes())?;
    s.set_read_timeout(None)?;
    Ok(s)
}

/// What a snapshot is compared with.
#[derive(Default)]
struct Seen {
    windows: Option<BTreeSet<String>>,
    layouts: Option<Value>,
}

impl Seen {
    fn event(&mut self, line: &str) -> Vec<Raw> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let data = v.get("data").unwrap_or(&Value::Null);
        match text(&v, "event") {
            // Entering a submap of the user's own means that a key was pressed,
            // which is noticed anyway.
            "submap" => data.as_str().and_then(parse_submap).into_iter().collect(),
            "windows" => {
                let all = data.as_array().into_iter().flatten();
                let now: BTreeSet<String> = all.map(|w| text(w, "id").to_owned()).collect();
                let before = self.windows.replace(now.clone()).unwrap_or_default();
                if now.is_subset(&before) {
                    vec![Raw::Focus]
                } else {
                    vec![Raw::Mapped, Raw::Focus]
                }
            }
            "layers" => vec![Raw::Focus],
            "keyboard_layout" => {
                let names = data.get("names").cloned();
                let changed = self.layouts.is_some() && self.layouts != names;
                self.layouts = names;
                changed
                    .then_some(Raw::Refresh(Refresh::Reload))
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

// ----------------------------------------------------------------- backend

/// What users should know, in their words.
fn notes() -> Vec<String> {
    [
        "While Quick write is on, apps do not see the Quick write keys pressed on their own, for example a virtual machine that is released with Right Ctrl. Shortcuts such as Right Ctrl + C and characters typed with AltGr work as before.",
        "If another key is down or goes down just before the listening bar appears, the hold does not start. Press the Quick write key again.",
        "Clicking a mouse button while you hold the Quick write key does not cancel the dictation. Pressing any other key does.",
        "The Quick write card appears on the screen the mouse pointer is on.",
        "The Quick write keys do nothing while one of your own Umbriel submaps is active, and in apps that turn compositor shortcuts off.",
        "With Umbriel 1.1.0, Quick write can only tell that the screen is locked when your screen locker is swaylock, gtklock, waylock or hyprlock. Let go of the key before you lock.",
        "If Umbriel has warnings about your configuration, it shows them again each time Quick write takes or gives back a key.",
        "While you hold AltGr, Escape goes to the app and does not cancel. Let go of the key first.",
    ]
    .map(str::to_owned)
    .into()
}

/// Umbriel refuses a rule list that causes a warning, also when the warning is
/// about one of the user's rules.
fn rules_step() -> Setup {
    Setup {
        id: "umbriel-window-rules",
        unlocks: &["hud"],
        run: false,
        text: "Fix the warnings about window rules in your Umbriel configuration. Until then Umbriel does not accept the rule that keeps the Quick write card from taking the keyboard.".into(),
        command: Some("umbriel config validate".into()),
    }
}

pub fn caps() -> Caps {
    Caps {
        keys: "modifier",
        stray: true,
        swallow: true,
        clipboard: false,
        hud: "managed",
        hud_over_fullscreen: true,
        window: true,
        field: false,
        // Binds go by symbol, and what most keymaps call F13 to F24 other keys
        // send as well: not offered.
        hold_keys: HoldKeys::new(&[
            ("right-modifier", "alone-taken"),
            ("left-modifier", "alone-taken"),
            ("modifier-pair", "alone-taken"),
            ("function", "taken"),
        ]),
        notes: notes(),
        setup: Vec::new(),
    }
}

/// The socket when the session is Umbriel's. `UMBRIEL_SOCKET` is inherited by a
/// desktop that is started inside Umbriel, but then it names another display.
pub fn socket() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let sock = var("UMBRIEL_SOCKET")?;
    let display = var("WAYLAND_DISPLAY")?;
    let mut name = std::ffi::OsString::from("umbriel-");
    name.push(display.file_name()?);
    name.push(".sock");
    (sock.file_name() == Some(&name) && crate::ax::connect(&sock).is_ok()).then_some(sock)
}

/// Can this Umbriel be served? Read-only.
pub fn look(sock: &Path) -> Result<()> {
    if let Err(Fail::Refused(_)) = config_get(sock, "keybinds") {
        bail!("Quick write needs Umbriel 1.1.0 or newer: this one cannot take keys at run time");
    }
    query(sock, "windows")?;
    let globals = crate::ax::with_deadline(Duration::from_millis(1000), || {
        Some(super::strays::available(
            &crate::conn::Conn::connect().ok()?.globals,
        ))
    });
    if globals == Some(false) {
        bail!("Quick write needs an Umbriel that reports input activity, and this one does not");
    }
    Ok(())
}

pub struct Umbriel {
    sock: PathBuf,
    hud: HudMatch,
    records: Records,
    sub: UnixStream,
    sink: Arc<std::sync::Mutex<RawSink>>,
    /// As asked for, before refusals.
    roles: Roles,
    holds: Binds,
    swallow: BTreeSet<SwallowKey>,
    /// The hold keys that are down.
    held: Option<Combo>,
    strays: Option<Strays>,
    /// `None`: could not be read. Nothing is bound then.
    user: Option<UserBinds>,
    names: Names,
    /// They are those of the keymap; else what keymaps usually have.
    names_read: bool,
    /// The roles without a key.
    refused: BTreeSet<Role>,
    /// See [`Backend::bound_again`].
    news: Option<KeyReport>,
    /// Binds that may be in Umbriel because of this process.
    live: Binds,
    /// The part of `live` Umbriel never confirmed.
    unsure: BTreeSet<String>,
    /// Something is not as it should be; `tick` tries again.
    dirty: bool,
    /// The keys could not be bound for want of an answer.
    failed: bool,
    /// The card's rule is wanted.
    rule: bool,
    /// It is still to be added.
    rule_dirty: bool,
    /// Umbriel refused it.
    rule_refused: bool,
    dirs: Vec<PathBuf>,
    /// Of the configuration the rule list was made from.
    stamp: Stamp,
    /// Of the configuration the keys were last looked at with.
    seen: Stamp,
    verified: Instant,
    released: bool,
}

impl Umbriel {
    pub fn start(
        sock: PathBuf,
        hud: HudMatch,
        guard: Option<records::Process>,
        sink: RawSink,
    ) -> Result<Self> {
        look(&sock)?;
        // Subscribed before anything is bound, so nothing is missed.
        let sub = subscribe(&sock)?;
        let records = Records::open(&record_dir(&sock)?, std::process::id(), guard)?;
        if let Err(e) = clean_dead(&sock, &records) {
            super::log(format!("leftovers of a killed process: {e:#}"));
        }
        let lock = records.lock()?;
        let me = std::process::id();
        // What an earlier `activate` of this process could not remove.
        let left = records
            .all::<Data>()
            .into_iter()
            .find(|e| e.pid == me && e.alive)
            .map(|e| e.data)
            .unwrap_or_default();
        records.write(&left)?;
        drop(lock);
        let user = UserBinds::read(&sock)?;
        let sink = Arc::new(std::sync::Mutex::new(sink));
        let dirs = config_dirs(&sock);
        let files = stamp(&dirs);
        let me = Self {
            seen: files.clone(),
            stamp: files,
            dirs,
            sock,
            hud,
            records,
            sub: sub.try_clone()?,
            sink: sink.clone(),
            roles: Roles::default(),
            holds: Binds::new(),
            swallow: BTreeSet::new(),
            held: None,
            strays: None,
            user: Some(user),
            names: key_names::default_names(),
            names_read: false,
            refused: BTreeSet::new(),
            news: None,
            dirty: !left.binds.is_empty(),
            live: left.binds,
            unsure: BTreeSet::new(),
            failed: false,
            rule: false,
            rule_dirty: left.rule.is_some(),
            rule_refused: false,
            verified: Instant::now(),
            released: false,
        };
        std::thread::Builder::new()
            .name("umbriel-events".into())
            .spawn(move || {
                let send = |raw, at| (sink.lock().unwrap_or_else(|p| p.into_inner()))(raw, at);
                let mut seen = Seen::default();
                let mut input = BufReader::new(sub);
                let mut line = String::new();
                loop {
                    line.clear();
                    match input.read_line(&mut line) {
                        Ok(1..) => {
                            let now = Instant::now();
                            seen.event(&line).into_iter().for_each(|r| send(r, now));
                        }
                        r => {
                            let why = r.err().map_or_else(String::new, |e| format!(": {e}"));
                            send(
                                Raw::Lost(format!("Umbriel IPC closed{why}")),
                                Instant::now(),
                            );
                            return;
                        }
                    }
                }
            })?;
        Ok(me)
    }

    fn wanted(&self) -> Binds {
        let mut all = swallow_binds(&self.swallow, self.held.as_ref());
        if let Some(user) = &self.user {
            all.retain(|chord, _| user.same(chord).is_none());
        }
        all.extend(self.holds.clone());
        all
    }

    fn record(&self, binds: Binds) -> Data {
        Data {
            binds,
            rule: (self.rule || self.rule_dirty).then(|| hud_rule(&self.hud)),
        }
    }

    /// Make Umbriel match what is wanted. The record names a bind before it is
    /// added and until its removal was confirmed. `Err` leaves the rest to
    /// `tick`.
    fn sync(&mut self) -> Result<()> {
        let want = self.wanted();
        if want == self.live && self.unsure.is_empty() {
            self.dirty = false;
            return Ok(());
        }
        self.dirty = true;
        let _lock = self.records.lock()?;
        let mut all = self.live.clone();
        all.extend(want.clone());
        self.records.write(&self.record(all.clone()))?;

        let add: serde_json::Map<String, Value> = want
            .iter()
            .filter(|(c, t)| self.live.get(*c) != Some(t) || self.unsure.contains(*c))
            .map(|(c, t)| (c.clone(), bind_value(t)))
            .collect();
        let mut failed = None;
        if !add.is_empty() {
            let chords: Vec<String> = add.keys().cloned().collect();
            match config_set(&self.sock, "keybinds", &Value::Object(add)) {
                Ok(()) => chords.iter().for_each(|c| {
                    self.unsure.remove(c);
                }),
                Err(Fail::Refused(e)) => {
                    failed = Some(Fail::Refused(e));
                    all.retain(|c, _| !chords.contains(c) || self.live.contains_key(c));
                }
                Err(e) => {
                    failed = Some(e);
                    self.unsure.extend(chords);
                }
            }
            self.live = all;
        }

        let others = self.records.others::<Data>();
        let needed = |c: &String| {
            others
                .iter()
                .any(|e| e.alive && e.data.binds.contains_key(c))
        };
        let gone: Vec<String> = (self.live.keys())
            .filter(|c| !want.contains_key(*c))
            .cloned()
            .collect();
        for chord in gone {
            if !needed(&chord)
                && let Err(e) = unset_bind(&self.sock, &chord)
            {
                failed.get_or_insert(e);
                break;
            }
            self.live.remove(&chord);
            self.unsure.remove(&chord);
        }
        self.records.write(&self.record(self.live.clone()))?;
        match failed {
            Some(e) => Err(e.into()),
            None => {
                self.dirty = false;
                Ok(())
            }
        }
    }

    /// The roles that do not collide with a bind of the user, and why the
    /// others are refused.
    fn allowed(&self, roles: &Roles) -> (Roles, KeyReport) {
        let (mut ok, mut report) = (Roles::default(), KeyReport::default());
        for (role, combo) in &roles.0 {
            let alone = Roles(BTreeMap::from([(*role, combo.clone())]));
            let why: Option<Refused> = match &self.user {
                None => Some(
                    "your Umbriel configuration could not be read"
                        .to_owned()
                        .into(),
                ),
                Some(u) => key_names::refusal(&self.names, combo).or_else(|| {
                    hold_binds(&alone, &self.names)
                        .keys()
                        .find_map(|c| u.same(c))
                        .or_else(|| combo.iter().find_map(|k| u.alone(*k)))
                        .map(|bind| Refused::owned(&hold::label(combo), "Umbriel", bind))
                }),
            };
            match why {
                Some(why) => drop(report.refused.insert(*role, why)),
                None => {
                    ok.0.insert(*role, combo.clone());
                    report.bound.push(*role);
                }
            }
        }
        (ok, report)
    }

    fn bind_keys(&mut self, roles: &Roles) -> KeyReport {
        let (ok, mut report) = self.allowed(roles);
        self.roles = roles.clone();
        self.failed = false;
        self.holds = hold_binds(&ok, &self.names);
        if let Err(e) = self.sync() {
            self.failed = matches!(e.downcast_ref(), None | Some(Fail::Lost(_)));
            report.fail(&format!("{e:#}"));
            self.holds.clear();
            if let Err(e) = self.sync() {
                super::log(format!("undoing the binds: {e:#}"));
            }
        }
        self.refused = report.refused.keys().copied().collect();
        report
    }

    /// Not while a virtual keyboard's keymap is on: then what is known stays.
    fn read_keymap(&mut self) {
        static READING: AtomicBool = AtomicBool::new(false);
        const LIMIT: Duration = Duration::from_millis(500);
        let read = || crate::input::layout::key_symbols(&crate::conn::Conn::connect().ok()?).ok();
        if let Some(keymap) = crate::ax::with_deadline_once(&READING, LIMIT, read) {
            self.names = key_names::names_in(&keymap);
            self.names_read = true;
        }
    }

    /// Read the configuration again and bind what it allows now.
    fn reread(&mut self) -> KeyReport {
        self.user = UserBinds::read(&self.sock)
            .inspect_err(|e| super::log(format!("cannot read the configuration: {e}")))
            .ok();
        self.read_keymap();
        let roles = self.roles.clone();
        self.bind_keys(&roles)
    }

    /// [`Self::reread`], and what is worse than before, for users.
    fn reread_news(&mut self) -> Vec<String> {
        let before = self.refused.clone();
        let mut report = self.reread();
        self.news = Some(report.clone());
        report.refused.retain(|r, _| !before.contains(r));
        report.problems().collect()
    }

    /// The card's rule, there or not as wanted.
    fn sync_rule(&mut self, again: bool) -> Result<()> {
        self.rule_dirty = true;
        let _lock = self.records.lock()?;
        self.records.write(&self.record(self.live.clone()))?;
        let mine = Data {
            rule: self.rule.then(|| hud_rule(&self.hud)),
            ..Data::default()
        };
        let others = self.records.others::<Data>();
        let alive = others.iter().filter(|e| e.alive).map(|e| &e.data);
        let ours = rules_of(alive.chain([&mine]));
        // Before the files are read: a change in between is seen next time.
        let stamp = stamp(&self.dirs);
        let done = apply_rules(&self.sock, &self.records, &ours, again);
        self.rule_refused = self.rule
            && done
                .as_ref()
                .is_err_and(|e| matches!(e.downcast_ref(), Some(Fail::Refused(_))));
        done?;
        self.stamp = stamp;
        self.rule_dirty = false;
        self.records.write(&self.record(self.live.clone()))
    }

    /// Umbriel tells nobody about a changed configuration: look at it. Problems
    /// worth reporting.
    fn verify(&mut self) -> Result<Vec<String>> {
        let now = UserBinds::read(&self.sock)?;
        let there = config_get(&self.sock, "keybinds")?.0;
        let missing = |c: &String| !there.get(c).is_some_and(is_ours);
        if self.live.keys().any(missing) {
            // `config unset --all`.
            self.live.retain(|c, _| !missing(c));
            self.dirty = true;
        }
        let files = stamp(&self.dirs);
        let changed = files != self.stamp;
        let mut news = Vec::new();
        // The files can also say something new about the keyboard.
        if self.user.as_ref() != Some(&now) || files != self.seen || !self.names_read {
            self.seen = files;
            news = self.reread_news();
        }
        if !self.rule {
            return Ok(news);
        }
        let rules = config_get(&self.sock, "window_rule")?.0;
        let mine = hud_rule(&self.hud);
        let there = rules.as_array().is_some_and(|r| r.contains(&mine));
        // Never while the card is there: for a moment it would have no rule.
        if (!there || changed) && !self.hud_is_there()? {
            self.sync_rule(changed)?;
        }
        Ok(news)
    }

    fn hud_is_there(&self) -> Result<bool> {
        let windows = query(&self.sock, "windows")?;
        let mut all = windows.as_array().into_iter().flatten();
        Ok(all.any(|w| text(w, "app_id") == self.hud.app_id && text(w, "title") == self.hud.title))
    }
}

impl Backend for Umbriel {
    fn caps(&self) -> Caps {
        Caps {
            hud: if self.rule_refused { "none" } else { "managed" },
            setup: self.rule_refused.then(rules_step).into_iter().collect(),
            ..caps()
        }
    }

    fn set_keys(&mut self, roles: &Roles) -> KeyReport {
        self.read_keymap();
        self.bind_keys(roles)
    }

    fn recheck(&mut self) -> KeyReport {
        if self.rule_refused
            && let Err(e) = self.sync_rule(false)
        {
            super::log(format!("the card's rule: {e:#}"));
        }
        self.reread()
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        self.news.take()
    }

    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()> {
        self.strays = None;
        self.held = Some(held.clone());
        if !self.swallow.is_empty() {
            self.sync()?;
        }
        let sink = self.sink.clone();
        self.strays = Some(Strays::watch(move |r| {
            if let Err(e) = r {
                super::log(format!("watching for other keys: {e:#}"));
            }
            // An end nobody could see any more is an end as well.
            let sink = sink.lock().unwrap_or_else(|p| p.into_inner());
            sink(Raw::Key(KeyEvent::Stray), Instant::now());
        })?);
        super::check_watch_time(pressed)
    }

    fn unwatch(&mut self) {
        self.strays = None;
        self.held = None;
        // The taken keys with the modifiers of the hold.
        self.dirty |= !self.swallow.is_empty();
    }

    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        let Some(user) = &self.user else {
            bail!("your Umbriel configuration could not be read");
        };
        let mut notes = Vec::new();
        for key in keys {
            if let Some(bind) = user.same(swallow_chord(*key)) {
                notes.push(format!(
                    "\"{bind}\" is bound in your Umbriel configuration and is left alone"
                ));
            }
        }
        self.swallow = keys.iter().copied().collect();
        self.sync()?;
        Ok(notes)
    }

    fn hud_prepare(&mut self) -> Result<()> {
        self.rule = true;
        self.sync_rule(false)
    }

    /// Positions count from the usable area of the screen the window is on, and
    /// Umbriel keeps it there.
    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()> {
        let windows = UmbrielWindows {
            sock: self.sock.clone(),
        };
        let (window, win) = windows
            .read()?
            .0
            .into_iter()
            .find(|(_, w)| w.id == id)
            .ok_or_else(|| anyhow!("no window {id}"))?;
        let there = win.rect.is_some_and(|r| (r.x, r.y) == (x, y));
        let area = win
            .workarea
            .filter(|a| (a.x..a.x + a.width).contains(&x) && (a.y..a.y + a.height).contains(&y));
        let to = match area {
            _ if there => return Ok(()),
            Some(a) => json!({"anchor": "top_left", "x": x - a.x, "y": y - a.y}),
            None => json!({"anchor": "bottom", "x": 0, "y": 0}),
        };
        let mut request = json!({"action": "window-move-to", "window": window});
        for (k, v) in to.as_object().into_iter().flatten() {
            request[k] = v.clone();
        }
        Ok(action(&self.sock, request)?)
    }

    fn locked(&self) -> Option<bool> {
        locked(&self.sock)
    }

    fn refresh(&mut self, what: Refresh) -> Vec<String> {
        match what {
            Refresh::Reload => {
                self.strays = None;
                self.held = None;
                let report = self.reread();
                let problems = report.problems().collect();
                self.news = Some(report);
                problems
            }
            _ => Vec::new(),
        }
    }

    fn set_guard(&mut self, guard: records::Process) -> Result<()> {
        let _lock = self.records.lock()?;
        self.records.set_guard(guard)
    }

    fn tick(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.user.is_none() || self.failed {
            self.news = Some(self.reread());
        }
        if self.verified.elapsed() >= VERIFY_EVERY && self.held.is_none() {
            self.verified = Instant::now();
            match self.verify() {
                Ok(news) => problems = news,
                Err(e) => super::log(format!("looking at the configuration: {e:#}")),
            }
            if let Err(e) = clean_dead(&self.sock, &self.records) {
                super::log(format!("leftovers of a killed process: {e:#}"));
            }
        }
        if self.dirty
            && let Err(e) = self.sync()
        {
            super::log(format!("still to do: {e:#}"));
        }
        if self.rule_dirty
            && !self.rule_refused
            && let Err(e) = self.sync_rule(false)
        {
            super::log(format!("the card's rule: {e:#}"));
        }
        problems
    }

    fn shutdown(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.strays = None;
        self.held = None;
        self.holds.clear();
        self.swallow.clear();
        // On an error the record still names everything: the guard goes on.
        let keys = self.sync();
        let had_rule = self.rule || self.rule_dirty;
        self.rule = false;
        let rule = if had_rule {
            self.sync_rule(false)
        } else {
            Ok(())
        };
        match keys.and(rule) {
            Ok(()) => self.records.remove(std::process::id()),
            Err(e) => super::log(format!("removing binds: {e:#}")),
        }
        let _ = self.sub.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_write::hold::parse_combo;

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .filter_map(|(r, n)| Some((*r, parse_combo(n).unwrap()?)))
                .collect(),
        )
    }

    fn chords(b: &Binds) -> Vec<&str> {
        b.keys().map(String::as_str).collect()
    }

    #[test]
    fn values_as_toml() {
        let v = json!({"a b": [1, 1.0, true, "x\"y\n"], "m": {"k": null, "n": -2}});
        assert_eq!(
            toml(&v),
            r#"{"a b" = [1, 1.0, true, "x\"y\n"], "m" = {"n" = -2}}"#
        );
        assert_eq!(toml(&json!([])), "[]");
        assert_eq!(toml(&json!({})), "{}");
    }

    #[test]
    fn hold_chords() {
        let names = key_names::default_names();
        let wanted = roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
        ]);
        let b = hold_binds(&wanted, &names);
        assert_eq!(
            chords(&b),
            ["cONTROL_R", "cTRL+sHIFT_R", "sHIFT+cONTROL_R", "sHIFT_R"]
        );
        assert_eq!(b["cTRL+sHIFT_R"], "105+62");
        // Right Alt has two names.
        let card = roles(&[(Role::Card, "right-option")]);
        let b = hold_binds(&card, &names);
        assert_eq!(chords(&b), ["aLT_R", "iSO_LEVEL3_SHIFT"]);
        assert!(b.values().all(|t| t == "108"));
        // Only what the keymap has, and only where no other key has it too.
        let on = |caps: &str, right: &str| {
            let keymap = [(66, caps), (108, right), (92, "ISO_Level3_Shift")];
            let names = key_names::names_in(&keymap.map(|(c, s)| (c, vec![s.to_owned()])));
            let all: Vec<String> = hold_binds(&card, &names).into_keys().collect();
            (all, key_names::refusal(&names, &card.0[&Role::Card]))
        };
        let (all, no) = on("Caps_Lock", "ISO_Level3_Shift");
        assert_eq!((all, no), (vec!["iSO_LEVEL3_SHIFT".to_owned()], None));
        let (all, no) = on("ISO_Level3_Shift", "Alt_R");
        assert_eq!(
            (all, no),
            (vec!["aLT_R".to_owned()], None),
            "lv3:caps_switch"
        );
        // Neo: Caps Lock is AltGr as well.
        let (all, no) = on("ISO_Level3_Shift", "ISO_Level3_Shift");
        assert!(all.is_empty());
        assert_eq!(
            no.unwrap().code,
            Some(super::super::proto::Code::NotOnKeyboard)
        );
    }

    #[test]
    fn binds_and_their_events() {
        let v = bind_value("105+62");
        assert_eq!(v["action"], "submap claude-qw-d-105+62");
        assert_eq!(v["submap"], "reset", "never stays in the submap");
        assert!(is_ours(&v));
        assert!(!is_ours(&json!("submap claude")) && !is_ours(&json!({"release": "x"})));

        let press = |key, with| Some(Raw::Key(KeyEvent::Press { key, with }));
        use HoldKey::{RightControl as Control, RightShift as Shift};
        assert_eq!(parse_submap("claude-qw-d-105"), press(Control, None));
        assert_eq!(
            parse_submap("claude-qw-d-105+62"),
            press(Shift, Some(Control))
        );
        let up = Some(Raw::Key(KeyEvent::Release));
        assert_eq!(parse_submap("claude-qw-u-105+62"), up);
        for k in SWALLOW_KEYS {
            for (edge, down) in [("d", true), ("u", false)] {
                let name = format!("claude-qw-{edge}-{}", k.vk());
                assert_eq!(parse_submap(&name), Some(Raw::Swallowed(k, down)));
            }
        }
        for other in ["resize", "claude-qw-", "claude-qw-x-105", "claude-qw-d-38"] {
            assert_eq!(parse_submap(other), None, "{other}");
        }
    }

    #[test]
    fn taken_keys_during_a_hold() {
        let keys = BTreeSet::from([SwallowKey::Escape, SwallowKey::Return]);
        assert_eq!(chords(&swallow_binds(&keys, None)), ["eSCAPE", "rETURN"]);
        let b = swallow_binds(&keys, Some(&Combo::from([HoldKey::RightControl])));
        assert_eq!(
            chords(&b),
            ["cTRL+eSCAPE", "cTRL+rETURN", "eSCAPE", "rETURN"]
        );
        // As in the other backends: whose Ctrl it is, is decided later.
        assert_eq!(b["cTRL+rETURN"], "ctrl-return");
        let both = Combo::from([HoldKey::RightControl, HoldKey::RightShift]);
        let b = swallow_binds(&keys, Some(&both));
        assert_eq!(b["cTRL+sHIFT+eSCAPE"], "escape");
        assert_eq!(b["cTRL+sHIFT+rETURN"], "return");
        // Asked for in its own right and with a held Ctrl: the same.
        let keys = BTreeSet::from([SwallowKey::CtrlReturn, SwallowKey::Return]);
        let b = swallow_binds(&keys, Some(&Combo::from([HoldKey::RightControl])));
        assert_eq!(b["cTRL+rETURN"], "ctrl-return");
    }

    #[test]
    fn what_the_user_has_bound() {
        let user = UserBinds::parse(
            &json!({
                "control_r": "spawn x",
                "Ctrl+Shift_R": {"release": "spawn y"},
                "Page_Up": "spawn z",
                "Tab": "unbind",
                "submap[resize],Escape": "submap reset",
                "Mod+Return": "spawn kitty",
                "aLT_R": bind_value("108"),
            }),
            &[SUPER],
        );
        assert_eq!(user.same("cONTROL_R"), Some("control_r"));
        assert_eq!(user.same("cTRL+sHIFT_R"), Some("Ctrl+Shift_R"));
        assert_eq!(user.same("pRIOR"), Some("Page_Up"));
        for free in ["tAB", "eSCAPE", "rETURN", "aLT_R", "sHIFT_R", "cTRL+eSCAPE"] {
            assert_eq!(user.same(free), None, "{free}");
        }
        // Umbriel's own.
        assert_eq!(user.same("aLT+tAB"), Some("Alt+Tab"));
        let user = UserBinds::parse(&json!({"Mod+Return": "spawn kitty"}), &[CTRL]);
        assert_eq!(user.same("cTRL+rETURN"), Some("Mod+Return"));
        assert_eq!(user.same("cTRL+eSCAPE"), Some("Mod+Escape"));
    }

    #[test]
    fn a_modifier_bound_alone() {
        let with = |mods: &[u8]| UserBinds::parse(&json!({"Mod": "spawn launcher"}), mods);
        assert_eq!(with(&[SUPER]).alone(HoldKey::RightControl), None);
        assert_eq!(with(&[CTRL]).alone(HoldKey::RightControl), Some("Mod"));
        assert_eq!(with(&[SUPER, ALT]).alone(HoldKey::RightOption), Some("Mod"));
        assert_eq!(parse_chord("Ctrl+Foo+x", 0), None);
    }

    #[test]
    fn windows_and_outputs() {
        let outputs = parse_outputs(&json!([
            {"name": "DP-1", "enabled": true, "focused": false, "scale": 1.5,
             "usable_area": {"x": 1600, "y": 30, "width": 853, "height": 450}},
            {"name": "DP-2", "enabled": false}]));
        assert_eq!(outputs.len(), 1);
        let w = json!({"id": "ffffffffffffffffffffffffffffffff", "app_id": "a", "title": "t",
            "pid": 42, "output": "DP-1", "x": 1700, "y": 40, "w": 100, "h": 50, "active": true});
        let (identifier, win) = parse_window(&w, &outputs).unwrap();
        assert_eq!(identifier.len(), 32);
        assert_eq!(win.id, (1 << 52) - 1, "exact as a JSON number");
        assert_eq!((win.pid, win.scale), (Some(42), 1.5));
        assert_eq!(win.workarea.unwrap().y, 30);
        let mut unknown = w.clone();
        unknown["pid"] = (-1).into();
        assert_eq!(parse_window(&unknown, &outputs).unwrap().1.pid, None);
        for bad in ["", "short", "zzzzzzzzzzzzzzzz", "00000000000000ff"] {
            assert_eq!(window_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn events() {
        let mut seen = Seen::default();
        let mut ev = |v: Value| seen.event(&v.to_string());
        assert_eq!(ev(json!({"event": "submap", "data": null})), []);
        assert_eq!(
            ev(json!({"event": "submap", "data": "claude-qw-u-105"})),
            [Raw::Key(KeyEvent::Release)]
        );
        let windows = |ids: &[&str]| {
            let all: Vec<Value> = ids.iter().map(|i| json!({"id": i})).collect();
            json!({"event": "windows", "data": all})
        };
        assert_eq!(ev(windows(&["a"])), [Raw::Mapped, Raw::Focus]);
        assert_eq!(ev(windows(&["a"])), [Raw::Focus]);
        assert_eq!(ev(windows(&["b"])), [Raw::Mapped, Raw::Focus]);
        assert_eq!(ev(windows(&[])), [Raw::Focus]);
        let layouts = |names: &[&str], n: u32| json!({"event": "keyboard_layout", "data": {"names": names, "current_index": n}});
        assert_eq!(ev(layouts(&["German"], 0)), []);
        assert_eq!(ev(layouts(&["German"], 1)), []);
        let reload = [Raw::Refresh(Refresh::Reload)];
        assert_eq!(ev(layouts(&["German", "Russian"], 0)), reload);
    }

    #[test]
    fn configuration_files() {
        let d = std::env::temp_dir().join(format!("wlroots-bridge-umb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (conf, dots) = (d.join("umbriel"), d.join("dots"));
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::create_dir_all(&dots).unwrap();
        std::fs::write(conf.join("config.toml"), "a").unwrap();
        std::fs::write(conf.join("notes.txt"), "a").unwrap();
        std::fs::write(dots.join("rules.toml"), "a").unwrap();
        // A linked directory, and one that leads back.
        std::os::unix::fs::symlink(&dots, conf.join("more")).unwrap();
        std::os::unix::fs::symlink(&conf, dots.join("back")).unwrap();
        let look = || stamp(&[conf.clone(), conf.clone()]);
        let before = look();
        assert_eq!(before.len(), 2, "{before:?}");
        std::fs::write(dots.join("rules.toml"), "ab").unwrap();
        assert_ne!(look(), before);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_cards_rule() {
        let hud = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        let rule = hud_rule(&hud);
        assert!(is_our_rule(&rule));
        assert_eq!(rule["match"]["title"][0], "^Claude Quick write$");
        assert!(!is_our_rule(&json!({"match": {"title": "x"}})));
        assert!(!is_our_rule(&json!({"match": {"title": ["x"]}})));
        // A record of another build is empty, never an error.
        let d: Data = serde_json::from_value(json!({"later": 1})).unwrap();
        assert_eq!(d, Data::default());
    }

    #[test]
    fn texts_for_users() {
        assert!(notes().iter().all(|n| n.ends_with('.')));
        assert!(!rules_step().run);
    }

    #[test]
    fn own_hold_keys() {
        let combo = |n: &str| super::super::hold::parse_combo(n).unwrap().unwrap();
        let binds = |n: &str| -> Vec<(String, String)> {
            let r = Roles(BTreeMap::from([(Role::Dictate, combo(n))]));
            let names = key_names::default_names();
            hold_binds(&r, &names).into_iter().collect()
        };
        // Not `f8`: the user's own bind of that name would go under.
        assert_eq!(binds("f8"), [("0xFfC5".to_owned(), "74".to_owned())]);
        for n in 1..=12 {
            let ours = &binds(&format!("f{n}"))[0].0;
            assert_eq!(canonical_key(ours), format!("f{n}"));
        }
        assert_eq!(binds("scroll-lock")[0].0, "sCROLL_LOCK");
        assert_eq!(binds("left-option")[0].0, "aLT_L");
        let pair = binds("left-control+right-shift");
        assert_eq!(pair.len(), 4);
        assert!(pair.contains(&("cTRL+sHIFT_R".into(), "37+62".into())));
        assert_eq!(
            parse_submap("claude-qw-d-74"),
            Some(Raw::Key(KeyEvent::Press {
                key: HoldKey::F(8),
                with: None
            }))
        );
        // It puts no modifier on the taken keys.
        let taken = BTreeSet::from([SwallowKey::Escape, SwallowKey::Return]);
        assert_eq!(
            swallow_binds(&taken, Some(&combo("f8"))),
            swallow_binds(&taken, None)
        );
        for theirs in ["F8", "f8", "0xffc5"] {
            let u = UserBinds::parse(&json!({theirs: "spawn x", "Ctrl+F9": "x"}), &[SUPER]);
            assert_eq!(u.same("0xFfC5"), Some(theirs));
            assert_eq!(u.same("0xFfC6"), None);
        }
        let u = UserBinds::parse(&json!({"F8": "spawn x"}), &[SUPER]);
        assert_eq!(u.alone(HoldKey::F(8)), None);
    }
}
