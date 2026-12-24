//! Quick write on Wayfire, measured on 0.11.0 and 0.10.1. Everything goes over
//! Wayfire's own socket (plugins `ipc`, `ipc-rules`, `command` and `wm-actions`).
//!
//! **Binds.** `command/register-binding` belongs to the connection it came over:
//! when that closes, also by a kill, Wayfire removes it. So nothing is recorded
//! and nothing is left behind. A bind takes its key away from applications, and
//! there is no way around that. For a hold key this costs little: the modifier
//! itself still reaches them, so Right Ctrl + C copies.
//!
//! **Release.** Binds of mode `release` exist, but while one is down the
//! `command` plugin runs no other bind, neither ours nor the user's. The end of a
//! hold is instead read from `keyboard-modifier-state-changed`. That event does
//! not say what changed, so every other modifier key is bound during a hold:
//! a change that no bind explains is the release ([`Edges`]).
//!
//! A hold key that is no modifier (F8) changes no modifier, so for that one there
//! is a bind of mode `release` beside the ordinary one, with the cost above while
//! it is down: a modifier pressed then is another key, and Escape reaches the
//! application. Wayfire 0.10 keeps a pointer to the client of a `release` bind
//! until the key goes up, so the end of this process in between crashes it
//! (measured); 0.11 does not. There such keys are not offered.
//!
//! **Other keys.** Binding them would take them away. During a hold the
//! compositor reports every input event without saying which ([`activity`]); what
//! neither a bind, a modifier nor the pointer explains is another key
//! ([`Judge`]).
//!
//! **HUD.** Wayfire has no rule to keep a new window from taking the focus, so
//! it is handed back in the same moment the window appears.
//!
//! **Lock.** No bind runs on a locked session and `get-focused-view` still names
//! the last window, but `view-focused` says "none" ([`Focus`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::activity::Activity;
use super::backend::{Backend, HudMatch, KeyReport, Raw, RawSink, Refresh, Win, Windows};
use super::hold::{Combo, HoldKey, KeyEvent, Modifier, Roles};
use super::lockers;
use super::proto::{Caps, Code, HoldKeys, Refused, Role, Setup, SwallowKey};
use super::{Refusal, records};
use crate::conn::Conn;
use crate::input::layout;
use crate::output::Rect;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ----------------------------------------------------------------- session

/// The running Wayfire, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub sock: PathBuf,
    /// Its configuration file, for the setup step.
    config: Option<PathBuf>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Where Wayfire puts its socket. A program that was started before the user
/// turned the `ipc` plugin on has no `WAYFIRE_SOCKET`.
fn default_socket(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let display = get("WAYLAND_DISPLAY").filter(|d| !d.contains('/'))?;
    Some(PathBuf::from(get("XDG_RUNTIME_DIR")?).join(format!("wayfire-{display}-.socket")))
}

/// `sure`: `WAYFIRE_SOCKET` belongs to the display this process is on. Without
/// that it, or the other signs, may be inherited from a session around this one.
fn paths(sure: bool, get: impl Fn(&str) -> Option<String>) -> Option<Paths> {
    let usual = default_socket(&get);
    let named = get("WAYFIRE_SOCKET").map(PathBuf::from);
    let config = get("WAYFIRE_CONFIG_FILE").map(PathBuf::from);
    let desktop = get("XDG_CURRENT_DESKTOP")
        .is_some_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("wayfire")));
    let found = if sure {
        named.is_some() && named == usual
    } else {
        named.is_some() || config.is_some() || desktop
    };
    Some(Paths {
        sock: named.or(usual).filter(|_| found)?,
        config,
    })
}

impl Paths {
    /// Certainly this session's: looked at before sway and Hyprland.
    pub fn here() -> Option<Self> {
        paths(true, env).filter(|p| crate::ax::connect(&p.sock).is_ok())
    }

    /// Any sign of Wayfire: looked at when no other compositor was found.
    pub fn any() -> Option<Self> {
        paths(false, env)
    }

    fn config(&self) -> PathBuf {
        let home = |sub: &str| env("HOME").map(|h| PathBuf::from(h).join(sub));
        self.config
            .clone()
            .or_else(|| env("XDG_CONFIG_HOME").map(|d| PathBuf::from(d).join("wayfire.ini")))
            .or_else(|| home(".config/wayfire.ini"))
            .unwrap_or_default()
    }
}

// --------------------------------------------------------------------- IPC

const CURSOR: &str = "window-rules/get_cursor_position";
const ANSWER: Duration = Duration::from_millis(1200);
const MAX_MESSAGE: usize = 64 << 20;

fn send(s: &mut UnixStream, method: &str, data: &Value) -> std::io::Result<()> {
    let body = json!({"method": method, "data": data}).to_string();
    let mut msg = Vec::with_capacity(body.len() + 4);
    msg.extend_from_slice(&(body.len() as u32).to_ne_bytes());
    msg.extend_from_slice(body.as_bytes());
    s.write_all(&msg)
}

fn recv(s: &mut UnixStream) -> Result<Value> {
    let mut head = [0u8; 4];
    s.read_exact(&mut head)?;
    let len = u32::from_ne_bytes(head) as usize;
    if len > MAX_MESSAGE {
        bail!("a message of {len} bytes");
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn checked(v: Value) -> Result<Value> {
    match v.get("error") {
        Some(e) => bail!("Wayfire: {}", e.as_str().unwrap_or("error")),
        None => Ok(v),
    }
}

/// Who waits for an answer. Wayfire answers in order.
enum Wait {
    Caller(Sender<Value>),
    /// `command/register-binding`: its id must be known before the next event.
    Bind(Want, Sender<Value>),
    /// See [`Edges`].
    Settled(u64),
    Nobody,
}

/// What a connection does with what Wayfire sends on its own.
trait Handler: Send {
    fn event(&mut self, link: &Link, event: &Value, at: Instant);
    fn bound(&mut self, _want: Want, _id: u64) {}
    fn settled(&mut self, _n: u64) {}
    fn closed(&mut self, _why: String) {}
}

/// One connection: requests from any thread, events on its own.
struct Link {
    /// Requests are written and queued under one lock, so that both have the
    /// same order.
    out: Mutex<(UnixStream, VecDeque<Wait>)>,
    alive: AtomicBool,
}

impl Link {
    fn open(sock: &Path, events: &[&str], mut handler: Box<dyn Handler>) -> Result<Arc<Self>> {
        let s = crate::ax::connect(sock).context("connect to Wayfire")?;
        // Events may be hours apart.
        s.set_read_timeout(None)?;
        let mut input = s.try_clone()?;
        let link = Arc::new(Self {
            out: Mutex::new((s, VecDeque::new())),
            alive: AtomicBool::new(true),
        });
        let me = link.clone();
        std::thread::Builder::new()
            .name("wayfire-events".into())
            .spawn(move || {
                loop {
                    let msg = recv(&mut input);
                    let at = Instant::now();
                    match msg {
                        Ok(v) if v.get("event").is_some() => handler.event(&me, &v, at),
                        Ok(v) => {
                            let wait = lock(&me.out).1.pop_front();
                            match wait {
                                Some(Wait::Caller(tx)) => drop(tx.send(v)),
                                Some(Wait::Bind(want, tx)) => {
                                    if let Some(id) = v.get("binding-id").and_then(Value::as_u64) {
                                        handler.bound(want, id);
                                    }
                                    drop(tx.send(v));
                                }
                                Some(Wait::Settled(n)) => handler.settled(n),
                                Some(Wait::Nobody) | None => {}
                            }
                        }
                        Err(e) => {
                            me.alive.store(false, Ordering::SeqCst);
                            // Nobody will answer the others.
                            lock(&me.out).1.clear();
                            handler.closed(format!("Wayfire IPC closed: {e:#}"));
                            return;
                        }
                    }
                }
            })?;
        if let Err(e) = link.call("window-rules/events/watch", &json!({ "events": events })) {
            link.close();
            return Err(e);
        }
        Ok(link)
    }

    fn post(&self, method: &str, data: &Value, wait: Wait) -> Result<()> {
        let mut out = lock(&self.out);
        if !self.alive.load(Ordering::SeqCst) {
            bail!("Wayfire does not answer any more");
        }
        out.1.push_back(wait);
        if let Err(e) = send(&mut out.0, method, data) {
            // Half a message may be out: the connection is of no use.
            let _ = out.0.shutdown(Shutdown::Both);
            return Err(e).context("write to Wayfire");
        }
        Ok(())
    }

    /// `Err`: no answer.
    fn wait(rx: &Receiver<Value>) -> Result<Value> {
        match rx.recv_timeout(crate::ax::patient(ANSWER)) {
            Ok(v) => Ok(v),
            Err(RecvTimeoutError::Timeout) => bail!("Wayfire did not answer in time"),
            Err(RecvTimeoutError::Disconnected) => bail!("Wayfire does not answer any more"),
        }
    }

    fn call(&self, method: &str, data: &Value) -> Result<Value> {
        let (tx, rx) = mpsc::channel();
        self.post(method, data, Wait::Caller(tx))?;
        checked(Self::wait(&rx)?)
    }

    fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = lock(&self.out).0.shutdown(Shutdown::Both);
    }
}

/// One request on a connection of its own.
fn ask(sock: &Path, method: &str, data: &Value) -> Result<Value> {
    let mut s = crate::ax::connect(sock).context("connect to Wayfire")?;
    send(&mut s, method, data)?;
    checked(recv(&mut s)?)
}

// ----------------------------------------------------------------- windows

fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k)?.as_f64()
}

/// `(x, y, width, height)`; whole numbers up to 0.10, not always since.
fn rect_of(v: Option<&Value>) -> Option<Rect> {
    let v = v?;
    let n = |k: &str| num(v, k).map(|n| n.round() as i32);
    let r = Rect {
        x: n("x")?,
        y: n("y")?,
        width: n("width")?,
        height: n("height")?,
    };
    (r.width > 0 && r.height > 0).then_some(r)
}

/// Window and work area positions are relative to the output.
#[derive(Debug, Clone, PartialEq)]
struct Output {
    id: u64,
    name: String,
    area: Rect,
    /// Global.
    workarea: Option<Rect>,
    scale: f64,
}

impl Output {
    fn global(&self, r: Rect) -> Rect {
        Rect {
            x: r.x.saturating_add(self.area.x),
            y: r.y.saturating_add(self.area.y),
            ..r
        }
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        let a = self.area;
        let within = |p: f64, from: i32, len: i32| {
            p >= f64::from(from) && p < f64::from(from) + f64::from(len)
        };
        within(x, a.x, a.width) && within(y, a.y, a.height)
    }
}

fn parse_outputs(v: &Value, scale: impl Fn(&str) -> Option<f64>) -> Vec<Output> {
    let one = |o: &Value| {
        let name = o.get("name")?.as_str()?.to_owned();
        let mut out = Output {
            id: o.get("id")?.as_u64()?,
            area: rect_of(o.get("geometry"))?,
            workarea: None,
            scale: scale(&name).unwrap_or(1.0),
            name,
        };
        out.workarea = rect_of(o.get("workarea")).map(|r| out.global(r));
        Some(out)
    };
    v.as_array().into_iter().flatten().filter_map(one).collect()
}

/// A mapped application window, else `None` (panels, launchers, menus and
/// leftovers are listed too).
fn parse_view(v: &Value, outputs: &[Output]) -> Option<Win> {
    let is = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    let text = |k: &str| {
        let s = v.get(k).and_then(Value::as_str).unwrap_or_default();
        // What Wayfire writes for "none".
        if s == "nil" {
            String::new()
        } else {
            s.to_owned()
        }
    };
    if v.get("role")?.as_str()? != "toplevel" || !is("mapped") {
        return None;
    }
    let id = v.get("id")?.as_u64().filter(|id| *id != 0)?;
    let on = v.get("output-id").and_then(Value::as_u64);
    let output = outputs.iter().find(|o| Some(o.id) == on);
    let global = |r: Rect| output.map(|o| o.global(r));
    let rect = rect_of(v.get("geometry"));
    // Inside a frame that Wayfire draws; a window that draws its own has its
    // shadow around `geometry` instead.
    let inner =
        rect_of(v.get("base-geometry")).filter(|b| rect.is_some_and(|r| b.x >= r.x && b.y >= r.y));
    Some(Win {
        id,
        pid: v
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p != 0),
        app_id: text("app-id"),
        instance: None,
        title: text("title"),
        rect: rect.and_then(global),
        content: inner.or(rect).and_then(global),
        scale: output.map_or(1.0, |o| o.scale),
        workarea: output.and_then(|o| o.workarea),
    })
}

/// What the last `view-focused` said. `get-focused-view` goes on naming the
/// last window while the screen is locked or a launcher has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Focus {
    /// No event yet.
    #[default]
    Unknown,
    /// Not a window.
    None,
    Window(u64),
}

fn focus_of(event: &Value) -> Focus {
    let view = event.get("view");
    let is_window = view.and_then(|v| v.get("role")?.as_str()) == Some("toplevel");
    match view.and_then(|v| v.get("id")?.as_u64()) {
        Some(id) if is_window => Focus::Window(id),
        _ => Focus::None,
    }
}

struct FocusEvents(Arc<Mutex<Focus>>);

impl Handler for FocusEvents {
    fn event(&mut self, _: &Link, event: &Value, _: Instant) {
        if name_of(event) == "view-focused" {
            *lock(&self.0) = focus_of(event);
        }
    }
}

fn name_of(event: &Value) -> &str {
    event.get("event").and_then(Value::as_str).unwrap_or("")
}

/// How long the scales of the outputs are believed.
const SCALES_AGE: Duration = Duration::from_secs(10);

/// Output names -> scale, which the IPC does not tell; when they were read, and
/// the output list of that time.
type Scales = Option<(Instant, Value, BTreeMap<String, f64>)>;

type Tracked = (Arc<Link>, Arc<Mutex<Focus>>);

struct WayfireWindows {
    sock: PathBuf,
    link: Mutex<Option<Tracked>>,
    scales: Mutex<Scales>,
}

impl WayfireWindows {
    fn link(&self) -> Result<Tracked> {
        let mut now = lock(&self.link);
        if let Some((l, f)) = &*now
            && l.alive.load(Ordering::SeqCst)
        {
            return Ok((l.clone(), f.clone()));
        }
        let focus = Arc::new(Mutex::new(Focus::Unknown));
        let events = Box::new(FocusEvents(focus.clone()));
        let link = Link::open(&self.sock, &["view-focused"], events)?;
        *now = Some((link.clone(), focus.clone()));
        Ok((link, focus))
    }

    fn outputs(&self, link: &Link) -> Result<Vec<Output>> {
        let list = link.call("window-rules/list-outputs", &json!({}))?;
        let mut known = lock(&self.scales);
        let current = |s: &Scales| {
            s.as_ref()
                .is_some_and(|(at, l, _)| at.elapsed() < SCALES_AGE && *l == list)
        };
        if !current(&known) {
            let read = crate::ax::with_deadline(Duration::from_millis(300), || {
                crate::screens::screens(&Conn::connect().ok()?).ok()
            });
            let scales = read.into_iter().flatten();
            let scales = scales.filter_map(|s| Some((s.name, s.scale?))).collect();
            *known = Some((Instant::now(), list.clone(), scales));
        }
        let scales = known.as_ref().map(|(_, _, s)| s);
        Ok(parse_outputs(&list, |n| scales?.get(n).copied()))
    }
}

impl Windows for WayfireWindows {
    fn focused(&self) -> Result<Option<Win>> {
        let (link, focus) = self.link()?;
        let active = link.call("window-rules/get-focused-view", &json!({}))?;
        // Every event before that answer has been read by now.
        let now = *lock(&focus);
        let active = active.get("info").cloned().unwrap_or(Value::Null);
        let view = match now {
            Focus::None => return Ok(None),
            Focus::Window(id) if active.get("id").and_then(Value::as_u64) != Some(id) => {
                match link.call("window-rules/view-info", &json!({ "id": id })) {
                    Ok(v) => v.get("info").cloned().unwrap_or(Value::Null),
                    // It has just been closed.
                    Err(_) => return Ok(None),
                }
            }
            Focus::Window(_) | Focus::Unknown => active,
        };
        if view.is_null() {
            return Ok(None);
        }
        Ok(parse_view(&view, &self.outputs(&link)?))
    }

    fn list(&self) -> Result<Vec<Win>> {
        let (link, _) = self.link()?;
        let views = link.call("window-rules/list-views", &json!({}))?;
        let outputs = self.outputs(&link)?;
        let views = views.as_array().into_iter().flatten();
        Ok(views.filter_map(|v| parse_view(v, &outputs)).collect())
    }

    fn focus(&self, id: u64) -> Result<()> {
        self.link()?
            .0
            .call("window-rules/focus-view", &json!({ "id": id }))
            .map(drop)
    }

    fn pointer_area(&self) -> Option<(Rect, f64)> {
        let (link, _) = self.link().ok()?;
        let (x, y) = cursor(&link).ok()?;
        let outputs = self.outputs(&link).ok()?;
        let o = outputs.iter().find(|o| o.contains(x, y))?;
        Some((o.workarea?, o.scale))
    }

    fn locked(&self) -> Option<bool> {
        lock_program(&self.sock).then_some(true)
    }

    fn position_layout(&self) -> Option<usize> {
        let (link, _) = self.link().ok()?;
        let option = json!({"option": "input/xkb_layout"});
        let configured = link.call("wayfire/get-config-option", &option).ok()?;
        let state = link.call("wayfire/get-keyboard-state", &json!({})).ok()?;
        active_layout(configured.get("value")?.as_str()?, &state)
    }
}

/// The layout that is on. After a paste the state is that of our own virtual
/// keyboard, which has a single layout.
fn active_layout(configured: &str, state: &Value) -> Option<usize> {
    let count = state.get("possible-layouts")?.as_array()?.len();
    let on = usize::try_from(state.get("layout-index")?.as_u64()?).ok()?;
    (configured.split(',').count() == count && on < count).then_some(on)
}

fn cursor(link: &Link) -> Result<(f64, f64)> {
    let v = link.call(CURSOR, &json!({}))?;
    let pos = v.get("pos").context("no cursor position")?;
    Ok((num(pos, "x").context("x")?, num(pos, "y").context("y")?))
}

/// Wayfire's IPC does not tell; without a known lock program the focus still
/// says "no window".
fn lock_program(sock: &Path) -> bool {
    lockers::running(&lockers::ANY, "WAYFIRE_SOCKET", sock)
}

pub fn windows(sock: &Path) -> Arc<dyn Windows> {
    Arc::new(WayfireWindows {
        sock: sock.to_owned(),
        link: Mutex::new(None),
        scales: Mutex::new(None),
    })
}

// ------------------------------------------------------------------- binds

/// What one of our binds is there for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum What {
    /// A hold key, with no modifier down.
    First(HoldKey),
    /// The release of a hold key that is no modifier. After [`What::First`]:
    /// Wayfire runs binds in the order they came, and none after this one.
    Up(HoldKey),
    /// The second key of a pair, with the modifier of the first one down.
    Second(HoldKey, HoldKey),
    /// Any other modifier key during a hold.
    Modifier,
    /// The left Ctrl or Shift key while the right one is down, or the other way
    /// round: that changes no modifier.
    Twin,
    Taken(SwallowKey),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Want {
    /// As Wayfire spells it: `<ctrl> KEY_RIGHTSHIFT`.
    binding: String,
    what: What,
}

/// evdev's names. The one with `COMPOSE` is the Menu key.
#[rustfmt::skip]
const FUNCTION: [&str; 24] = [
    "KEY_F1", "KEY_F2", "KEY_F3", "KEY_F4", "KEY_F5", "KEY_F6", "KEY_F7", "KEY_F8",
    "KEY_F9", "KEY_F10", "KEY_F11", "KEY_F12", "KEY_F13", "KEY_F14", "KEY_F15", "KEY_F16",
    "KEY_F17", "KEY_F18", "KEY_F19", "KEY_F20", "KEY_F21", "KEY_F22", "KEY_F23", "KEY_F24",
];

fn key_name(key: HoldKey) -> &'static str {
    match key {
        HoldKey::RightControl => "KEY_RIGHTCTRL",
        HoldKey::RightShift => "KEY_RIGHTSHIFT",
        HoldKey::RightOption => "KEY_RIGHTALT",
        HoldKey::LeftControl => "KEY_LEFTCTRL",
        HoldKey::LeftShift => "KEY_LEFTSHIFT",
        HoldKey::LeftOption => "KEY_LEFTALT",
        HoldKey::F(n) => FUNCTION[usize::from(n.clamp(1, 24)) - 1],
        HoldKey::Pause => "KEY_PAUSE",
        HoldKey::ScrollLock => "KEY_SCROLLLOCK",
        HoldKey::Insert => "KEY_INSERT",
        HoldKey::Menu => "KEY_COMPOSE",
    }
}

/// Wayfire's name for the modifier. Right Alt as AltGr is one that Wayfire has
/// no name for: with it down no bind runs.
fn modifier(key: Modifier) -> &'static str {
    match key {
        Modifier::Control => "ctrl",
        Modifier::Shift => "shift",
        Modifier::Option => "alt",
    }
}

fn with_modifiers(held: &Combo, key: &str) -> String {
    let mods = held.iter().filter_map(|k| k.modifier());
    let mods = mods.map(|m| format!("<{}> ", modifier(m)));
    mods.chain([key.to_owned()]).collect()
}

fn taken_name(key: SwallowKey) -> &'static str {
    match key {
        SwallowKey::Escape => "KEY_ESC",
        SwallowKey::Return => "KEY_ENTER",
        SwallowKey::CtrlReturn => "<ctrl> KEY_ENTER",
        SwallowKey::Tab => "KEY_TAB",
        SwallowKey::PageUp => "KEY_PAGEUP",
        SwallowKey::PageDown => "KEY_PAGEDOWN",
    }
}

/// Keys that change the modifier state.
const MODIFIER_KEYS: [&str; 10] = [
    "KEY_LEFTCTRL",
    "KEY_RIGHTCTRL",
    "KEY_LEFTSHIFT",
    "KEY_RIGHTSHIFT",
    "KEY_LEFTALT",
    "KEY_RIGHTALT",
    "KEY_LEFTMETA",
    "KEY_RIGHTMETA",
    "KEY_CAPSLOCK",
    "KEY_NUMLOCK",
];

/// Every bind for these roles and taken keys while `held` are down.
fn wanted(roles: &Roles, taken: &BTreeSet<SwallowKey>, held: Option<&Combo>) -> BTreeSet<Want> {
    let mut out = BTreeSet::new();
    let mut add = |binding: String, what: What| {
        out.insert(Want { binding, what });
    };
    let mut used = BTreeSet::new();
    for key in roles.keys() {
        add(key_name(key).to_owned(), What::First(key));
        if !key.is_modifier() {
            add(key_name(key).to_owned(), What::Up(key));
        }
    }
    for (first, key) in roles.pairs() {
        let binding = with_modifiers(&Combo::from([first]), key_name(key));
        used.insert(binding.clone());
        add(binding, What::Second(first, key));
    }
    for key in taken {
        add(taken_name(*key).to_owned(), What::Taken(*key));
    }
    // While a key with a `release` bind is down no other bind runs.
    if let Some(held) = held.filter(|h| h.iter().all(|k| k.is_modifier())) {
        for key in MODIFIER_KEYS {
            let binding = with_modifiers(held, key);
            if !held.iter().any(|h| key_name(*h) == key) && !used.contains(&binding) {
                // Not Alt: AltGr is another modifier.
                let twin = |h: &HoldKey| match h.modifier() {
                    Some(Modifier::Control) => key.ends_with("CTRL"),
                    Some(Modifier::Shift) => key.ends_with("SHIFT"),
                    _ => false,
                };
                let is_twin = held.iter().any(twin);
                add(binding, if is_twin { What::Twin } else { What::Modifier });
            }
        }
        // Whether the Ctrl of Ctrl+Return is a hold key is decided later.
        for key in taken.iter().filter(|k| **k != SwallowKey::CtrlReturn) {
            let what = match key {
                SwallowKey::Return if with_modifiers(held, "") == "<ctrl> " => {
                    SwallowKey::CtrlReturn
                }
                k => *k,
            };
            add(with_modifiers(held, taken_name(*key)), What::Taken(what));
        }
    }
    out
}

/// A bind of the user's: modifiers and key of one alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UserBind {
    combo: (BTreeSet<String>, String),
    /// Where it stands, as shown to users.
    shown: String,
}

/// `<ctrl> <alt> KEY_X`. `None` for buttons, gestures and everything else.
fn parse_combo(text: &str) -> Option<(BTreeSet<String>, String)> {
    let (mut mods, mut key) = (BTreeSet::new(), None);
    let spaced = text.replace('>', "> ");
    for word in spaced.split_whitespace() {
        if let Some(m) = word.strip_prefix('<').and_then(|w| w.strip_suffix('>')) {
            mods.insert(m.to_owned());
        } else if word.starts_with("KEY_") && key.is_none() {
            key = Some(word.to_owned());
        } else {
            return None;
        }
    }
    Some((mods, key?))
}

/// The key binds in one option's value: a text, or a list of `[name, ...]`.
fn binds_in(section: &str, option: &str, value: &Value, out: &mut Vec<UserBind>) {
    let mut add = |text: &str, shown: String| {
        for combo in text.split('|').filter_map(parse_combo) {
            let shown = shown.clone();
            out.push(UserBind { combo, shown });
        }
    };
    match value {
        Value::String(s) => add(s, format!("[{section}] {option}")),
        Value::Array(list) => {
            for entry in list.iter().filter_map(Value::as_array) {
                let mut words = entry.iter().filter_map(Value::as_str);
                let name = words.next().unwrap_or(option);
                words.for_each(|w| add(w, format!("[{section}] {name}")));
            }
        }
        _ => {}
    }
}

/// Every bind Wayfire knows; before 0.11 only those of the `command` plugin.
fn read_user_binds(sock: &Path) -> Result<Vec<UserBind>> {
    let mut out = Vec::new();
    if let Ok(all) = ask(sock, "wayfire/list-config-options", &json!({})) {
        let sections = all.get("options").and_then(Value::as_object);
        for (section, options) in sections.into_iter().flatten() {
            for (option, v) in options.as_object().into_iter().flatten() {
                if let Some(v) = v.get("value") {
                    binds_in(section, option, v, &mut out);
                }
            }
        }
        return Ok(out);
    }
    for option in [
        "bindings",
        "repeatable_bindings",
        "always_bindings",
        "release_bindings",
    ] {
        let name = json!({"option": format!("command/{option}")});
        let v = ask(sock, "wayfire/get-config-option", &name)?;
        binds_in(
            "command",
            option,
            v.get("value").unwrap_or(&Value::Null),
            &mut out,
        );
    }
    Ok(out)
}

fn clash<'a>(user: &'a [UserBind], binding: &str) -> Option<&'a UserBind> {
    let combo = parse_combo(binding)?;
    user.iter().find(|b| b.combo == combo)
}

// ------------------------------------------------------------- key edges

/// Tells the release of a hold key from other modifier changes.
///
/// A modifier key runs its bind and then changes the modifiers, and Wayfire does
/// both in one step. So the change that belongs to a bind comes before the answer
/// to a request that was sent when the bind ran ([`Events::expect`]), however long
/// either takes to get here. One that has not come by then never does: a Compose
/// key changes nothing, and that must not hide a release ([`What::Twin`] is known
/// to be such a key).
#[derive(Debug, Default)]
struct Edges {
    down: bool,
    /// The key that is down is no modifier. Its release has a bind.
    plain: bool,
    /// Binds whose own change can still come, by number.
    own: VecDeque<u64>,
    /// The number of the last one.
    last: u64,
    /// The bind of the hold key, until it is known whether the modifiers changed.
    press: Option<u64>,
    /// They did not.
    nothing_changed: bool,
    /// Everything that explains an input event.
    seen: u64,
}

impl Edges {
    /// A bind ran: its number, for [`Self::settled`].
    fn expect(&mut self) -> u64 {
        self.seen += 1;
        self.last += 1;
        self.own.push_back(self.last);
        self.last
    }

    /// No change of bind `n`, or of one before it, can come any more.
    fn settled(&mut self, n: u64) {
        let missing = self.own.contains(&n);
        self.own.retain(|o| *o > n);
        if self.press == Some(n) {
            self.press = None;
            self.nothing_changed = missing;
        }
    }

    fn press(&mut self, key: HoldKey) -> u64 {
        self.down = true;
        self.own.clear();
        // Scroll Lock is a modifier for Wayfire 0.11.
        self.plain = !key.is_modifier();
        self.nothing_changed = false;
        let n = self.expect();
        self.press = Some(n);
        n
    }

    /// The `release` bind ran. `true`: the hold key went up.
    fn up(&mut self) -> bool {
        self.seen += 1;
        std::mem::take(&mut self.plain) && std::mem::take(&mut self.down)
    }

    /// The modifiers changed. What that means for the hold.
    fn changed(&mut self) -> Option<KeyEvent> {
        self.seen += 1;
        if self.own.pop_front().is_some() {
            None
        } else if self.plain {
            self.down.then_some(KeyEvent::Stray)
        } else {
            std::mem::take(&mut self.down).then_some(KeyEvent::Release)
        }
    }
}

/// What the event thread shares with the others.
struct Shared {
    binds: Mutex<HashMap<u64, Want>>,
    edges: Mutex<Edges>,
    /// The window that gets the focus back from a card that has just appeared.
    target: AtomicU64,
    /// The card may appear.
    hud_ready: AtomicBool,
}

struct Events {
    shared: Arc<Shared>,
    hud: HudMatch,
    own_pid: u32,
    sink: Arc<Mutex<RawSink>>,
}

fn emit(sink: &Mutex<RawSink>, raw: Raw, at: Instant) {
    lock(sink)(raw, at);
}

impl Events {
    /// Have [`Edges::settled`] called for bind `n`. What is asked for does not
    /// matter.
    fn expect(link: &Link, n: u64) {
        // An error here is the end of the connection, which is reported.
        let _ = link.post(CURSOR, &json!({}), Wait::Settled(n));
    }

    fn bind_ran(&mut self, link: &Link, id: u64, at: Instant) {
        let Some(what) = lock(&self.shared.binds).get(&id).map(|w| w.what) else {
            return;
        };
        let mut edges = lock(&self.shared.edges);
        let mut raws = Vec::new();
        match what {
            What::First(key) => {
                Self::expect(link, edges.press(key));
                raws.push(Raw::Key(KeyEvent::Press { key, with: None }));
            }
            What::Up(_) => {
                if edges.up() {
                    raws.push(Raw::Key(KeyEvent::Release));
                }
            }
            // The left modifier is down: nothing of ours.
            What::Second(..) | What::Modifier | What::Twin if !edges.down => edges.seen += 1,
            What::Second(first, key) => {
                Self::expect(link, edges.expect());
                let with = Some(first);
                raws.push(Raw::Key(KeyEvent::Press { key, with }));
            }
            What::Modifier => {
                Self::expect(link, edges.expect());
                raws.push(Raw::Key(KeyEvent::Stray));
            }
            What::Twin => {
                edges.seen += 1;
                raws.push(Raw::Key(KeyEvent::Stray));
            }
            What::Taken(key) => {
                edges.seen += 1;
                if edges.down {
                    raws.push(Raw::Key(KeyEvent::Stray));
                }
                raws.extend([Raw::Swallowed(key, true), Raw::Swallowed(key, false)]);
            }
        }
        drop(edges);
        raws.into_iter().for_each(|r| emit(&self.sink, r, at));
    }

    /// A new window has just been given the focus. When it is the card: above
    /// everything, on every workspace, and the focus back to where it was.
    fn mapped(&mut self, link: &Link, view: &Value) {
        let is_hud = parse_view(view, &[]).is_some_and(|w| self.hud.is_hud(&w, self.own_pid));
        if !is_hud || !self.shared.hud_ready.load(Ordering::SeqCst) {
            return;
        }
        let id = &view["id"];
        let _ = link.post(ON_TOP, &json!({"view_id": id, "state": true}), Wait::Nobody);
        let _ = link.post(
            "window-rules/configure-view",
            &json!({"id": id, "sticky": true}),
            Wait::Nobody,
        );
        match self.shared.target.load(Ordering::SeqCst) {
            0 => {}
            back => {
                let _ = link.post(
                    "window-rules/focus-view",
                    &json!({ "id": back }),
                    Wait::Nobody,
                );
            }
        }
    }
}

impl Handler for Events {
    fn event(&mut self, link: &Link, event: &Value, at: Instant) {
        match name_of(event) {
            "command-binding" => {
                if let Some(id) = event.get("binding-id").and_then(Value::as_u64) {
                    self.bind_ran(link, id, at);
                }
            }
            MODIFIERS => {
                let change = lock(&self.shared.edges).changed();
                if let Some(k) = change {
                    emit(&self.sink, Raw::Key(k), at);
                }
            }
            "view-focused" => {
                let view = &event["view"];
                let hud = parse_view(view, &[]).is_some_and(|w| self.hud.is_hud(&w, self.own_pid));
                if !hud {
                    let id = match focus_of(event) {
                        Focus::Window(id) => id,
                        _ => 0,
                    };
                    self.shared.target.store(id, Ordering::SeqCst);
                }
                emit(&self.sink, Raw::Focus, at);
            }
            "view-mapped" => {
                self.mapped(link, &event["view"]);
                emit(&self.sink, Raw::Mapped, at);
            }
            _ => {}
        }
    }

    fn settled(&mut self, n: u64) {
        lock(&self.shared.edges).settled(n);
    }

    fn bound(&mut self, want: Want, id: u64) {
        lock(&self.shared.binds).insert(id, want);
    }

    fn closed(&mut self, why: String) {
        emit(&self.sink, Raw::Lost(why), Instant::now());
    }
}

// -------------------------------------------------------------- other keys

/// Input this soon after the press can be a key that was down before, going up:
/// once. Twice is a key that was pressed and let go.
const SETTLE: Duration = Duration::from_millis(150);
/// Input events of one key or click come closer together than this, those of
/// different ones do not.
const QUIET: Duration = Duration::from_millis(25);
/// A key makes one or two input events, a click two each way. More in a row is a
/// pointer that is pushed against the edge of the screen.
const ONE_KEY: usize = 3;

/// What the compositor knows when an input event was reported.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    seen: u64,
    pointer: (f64, f64),
}

/// Finds the input events of a hold that only another key or a click explains.
#[derive(Debug)]
struct Judge {
    pressed: Instant,
    last: Look,
    /// Something came before [`SETTLE`] was over.
    early: bool,
}

impl Judge {
    /// `events` came in a row, the first at `at`; `now` is what is known after
    /// them.
    fn is_key(&mut self, at: Instant, events: usize, now: Look) -> bool {
        let same = std::mem::replace(&mut self.last, now) == now;
        if !same || events > ONE_KEY {
            return false;
        }
        let settled = at.saturating_duration_since(self.pressed) >= SETTLE;
        settled || std::mem::replace(&mut self.early, true)
    }
}

/// The running hold's judge, by number.
type SharedJudge = Arc<Mutex<Option<(u32, Judge)>>>;

fn look(link: &Link, shared: &Shared) -> Result<Look> {
    let pointer = cursor(link)?;
    // After the answer: what came before it has been read.
    let seen = lock(&shared.edges).seen;
    Ok(Look { seen, pointer })
}

/// Turns reports into [`KeyEvent::Stray`]. Ends with the sender of `reports`.
fn judge_reports(
    reports: &Receiver<(u32, Instant)>,
    judge: &Mutex<Option<(u32, Judge)>>,
    link: &Link,
    shared: &Shared,
    sink: &Mutex<RawSink>,
) {
    while let Ok((round, at)) = reports.recv() {
        let mut events = 1;
        let mut newest = round;
        // A pointer that keeps moving must not keep this waiting for ever.
        while at.elapsed() < Duration::from_millis(200)
            && let Ok((r, _)) = reports.recv_timeout(QUIET)
        {
            events += 1;
            newest = r;
        }
        if !matches!(&*lock(judge), Some((n, _)) if *n == newest) {
            continue;
        }
        let Ok(now) = look(link, shared) else {
            continue;
        };
        let key = match &mut *lock(judge) {
            Some((n, j)) if *n == newest => j.is_key(at, events, now),
            _ => false,
        };
        if key {
            emit(sink, Raw::Key(KeyEvent::Stray), at);
        }
    }
}

// ------------------------------------------------------------------- setup

const ON_TOP: &str = "wm-actions/set-always-on-top";
const MODIFIERS: &str = "keyboard-modifier-state-changed";

/// Methods this backend calls, and the plugin each comes from.
const NEEDS: [(&str, &str); 9] = [
    ("command/register-binding", "command"),
    ("command/unregister-binding", "command"),
    ("window-rules/events/watch", "ipc-rules"),
    ("window-rules/list-views", "ipc-rules"),
    ("window-rules/list-outputs", "ipc-rules"),
    ("window-rules/configure-view", "ipc-rules"),
    ("window-rules/focus-view", "ipc-rules"),
    ("window-rules/get-focused-view", "ipc-rules"),
    (ON_TOP, "wm-actions"),
];

/// Wayfire's own list for a configuration without one (0.10 and 0.11).
const DEFAULT_PLUGINS: &str = "alpha animate autostart command cube decoration expo fast-switcher fisheye foreign-toplevel grid gtk-shell idle invert move oswitch place resize session-lock shortcuts-inhibit switcher vswitch wayfire-shell window-rules wobbly wrot zoom";
const PLUGINS: [&str; 4] = ["ipc", "ipc-rules", "command", "wm-actions"];

/// The `plugins` value of `[core]`, continued lines included.
fn configured_plugins(ini: &str) -> Option<Vec<String>> {
    let joined = ini.replace("\\\n", " ");
    let mut core = false;
    let mut found = None;
    for line in joined.lines().map(str::trim) {
        if line.starts_with('[') {
            core = line.starts_with("[core]");
        } else if core
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == "plugins"
        {
            let value = value.split('#').next().unwrap_or("");
            found = Some(value.split_whitespace().map(str::to_owned).collect());
        }
    }
    found
}

/// The step that turns `missing` plugins on. We never change the file.
fn plugin_step(config: &Path, missing: &[&str], has_line: bool) -> Setup {
    let words = missing.join(" ");
    let quoted = shell_path(config);
    let (text, command) = if has_line {
        (
            format!(
                "Turn on the Wayfire plugins Quick write needs: add \"{words}\" to the \"plugins\" line in the [core] section of your Wayfire configuration. Wayfire picks the change up at once."
            ),
            format!(
                "sed -i --follow-symlinks '/^\\[core\\]/,/^\\[/s/^[[:space:]]*plugins[[:space:]]*=/& {words}/' {quoted}"
            ),
        )
    } else {
        (
            format!(
                "Turn on the Wayfire plugins Quick write needs ({words}): your Wayfire configuration has no \"plugins\" line yet. Add one with Wayfire's own list and these to its [core] section."
            ),
            format!("printf '\\n[core]\\nplugins = {DEFAULT_PLUGINS} {words}\\n' >> {quoted}"),
        )
    };
    Setup {
        id: "wayfire-plugins",
        unlocks: &["keys", "window", "hud"],
        run: false,
        text,
        command: Some(command),
    }
}

/// For a command line; `~` instead of the home directory where that works.
fn shell_path(p: &Path) -> String {
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b))
    };
    let text = p.to_string_lossy();
    if let Some(rest) = env("HOME").and_then(|h| text.strip_prefix(&h).map(str::to_owned))
        && rest.starts_with('/')
        && plain(&rest)
    {
        return format!("~{rest}");
    }
    if plain(&text) {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

const TOO_OLD: &str = "Quick write needs Wayfire 0.10 or newer";

fn silent(e: anyhow::Error) -> Refusal {
    format!("Wayfire does not answer: {e:#}").into()
}

/// Can this Wayfire be served? Read-only.
pub fn look_at(paths: &Paths) -> Result<(), Refusal> {
    let ini = std::fs::read_to_string(paths.config()).unwrap_or_default();
    let listed = configured_plugins(&ini);
    let step = |missing: &[&str]| Refusal {
        reason: format!(
            "Wayfire's plugins for other programs are not turned on ({})",
            missing.join(", ")
        ),
        setup: vec![plugin_step(&paths.config(), missing, listed.is_some())],
    };
    let methods = match crate::ax::connect(&paths.sock) {
        Ok(_) => ask(&paths.sock, "list-methods", &json!({})).map_err(silent)?,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            let now: Vec<String> = listed
                .clone()
                .unwrap_or_else(|| DEFAULT_PLUGINS.split(' ').map(str::to_owned).collect());
            let missing: Vec<&str> = PLUGINS
                .into_iter()
                .filter(|p| !now.iter().any(|n| n == p))
                .collect();
            if missing.contains(&"ipc") {
                return Err(step(&missing));
            }
            return Err("Wayfire does not answer (its \"ipc\" plugin is turned on)"
                .to_owned()
                .into());
        }
        Err(e) => return Err(silent(e.into())),
    };
    let there: BTreeSet<&str> = methods
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut missing: Vec<&str> = NEEDS
        .into_iter()
        .filter(|(m, _)| !there.contains(m))
        .map(|(_, p)| p)
        .collect();
    missing.dedup();
    if missing.is_empty() {
        return watchable(&paths.sock);
    }
    // Turned on, but without what is needed.
    let on = |p: &&str| {
        listed
            .as_ref()
            .is_some_and(|l| l.iter().any(|n| n.as_str() == *p))
    };
    if missing.iter().any(on) {
        return Err(TOO_OLD.to_owned().into());
    }
    Err(step(&missing))
}

/// 0.9 has every method, but not the event that tells a release.
fn watchable(sock: &Path) -> Result<(), Refusal> {
    let events = json!({"events": [MODIFIERS]});
    ask(sock, "window-rules/events/watch", &events)
        .map(drop)
        .map_err(|e| {
            if format!("{e:#}").contains("Event not found") {
                TOO_OLD.to_owned().into()
            } else {
                silent(e)
            }
        })
}

/// Wayfire 0.11.0. From then on it survives the end of a client whose `release`
/// bind is down (see the module text).
const SAFE_RELEASE: u64 = 20_260_726;

/// Can the release of a key that is no modifier be asked for?
pub fn reports_releases(sock: &Path) -> bool {
    ask(sock, "wayfire/configuration", &json!({}))
        .ok()
        .and_then(|v| v.get("api-version")?.as_u64())
        .is_some_and(|v| v >= SAFE_RELEASE)
}

pub const NEEDS_011: &str = "needs Wayfire 0.11 or newer";

/// What users should know, in their words. `releases`: see [`reports_releases`].
fn notes(releases: bool) -> Vec<String> {
    let taken = "If the Quick write key is a function key such as F8: while you hold it, the shortcuts of your Wayfire configuration do nothing, and Escape cancels the dictation but also reaches the app. If two Claude profiles use the same function key, only one of them gets it at a time.";
    [
        "While Quick write is on, apps do not notice the Quick write key when you press it alone. Together with another key it works as usual, for example Right Ctrl + C.",
        "A key you press while the mouse is moving does not cancel the dictation.",
        "Do not remove \"command\" from the plugins in your Wayfire configuration while Quick write is on: a fault in Wayfire can then end your session. Turn Quick write off first.",
    ]
    .into_iter()
    .chain(releases.then_some(taken))
    .map(str::to_owned)
    .collect()
}

/// `releases`: see [`reports_releases`].
pub fn caps(releases: bool) -> Caps {
    let mut classes = vec![
        ("right-modifier", "alone-taken"),
        ("left-modifier", "alone-taken"),
        ("modifier-pair", "alone-taken"),
    ];
    if releases {
        classes.extend([("function", "taken"), ("function-high", "taken")]);
    }
    Caps {
        hold_keys: HoldKeys::new(&classes),
        keys: "modifier",
        stray: true,
        swallow: true,
        clipboard: false,
        hud: "managed",
        hud_over_fullscreen: true,
        window: true,
        field: false,
        notes: notes(releases),
        setup: Vec::new(),
    }
}

// ----------------------------------------------------------------- backend

pub struct Wayfire {
    sock: PathBuf,
    /// See [`reports_releases`].
    releases: bool,
    link: Arc<Link>,
    shared: Arc<Shared>,
    /// `None`: no reports, so other keys go unnoticed.
    activity: Option<Activity>,
    judge: SharedJudge,
    rounds: AtomicU32,
    /// As asked for, before refusals.
    roles: Roles,
    /// Those that are bound.
    bound: Roles,
    taken: BTreeSet<SwallowKey>,
    held: Option<Combo>,
    /// `None`: could not be read. Nothing is bound then.
    user: Option<Vec<UserBind>>,
    /// Keys that turned out to be no modifiers in the user's layout.
    odd: BTreeSet<HoldKey>,
    /// The roles without a key.
    refused: BTreeSet<Role>,
    /// See [`Backend::bound_again`].
    news: Option<KeyReport>,
    /// The configuration file, and what it was when it was last read.
    config: PathBuf,
    stamp: Stamp,
    looked: Instant,
    dirty: bool,
}

/// Target, time and size of a file.
type Stamp = Option<(PathBuf, SystemTime, u64)>;

fn stamp(file: &Path) -> Stamp {
    let m = std::fs::metadata(file).ok()?;
    Some((file.canonicalize().ok()?, m.modified().ok()?, m.len()))
}

/// How often the configuration file is looked at: Wayfire does not tell that it
/// was read again.
const LOOK_EVERY: Duration = Duration::from_secs(5);

impl Wayfire {
    pub fn start(paths: &Paths, hud: HudMatch, own_pid: u32, sink: RawSink) -> Result<Self> {
        let sock = &*paths.sock;
        let sink = Arc::new(Mutex::new(sink));
        let shared = Arc::new(Shared {
            binds: Mutex::default(),
            edges: Mutex::default(),
            target: AtomicU64::new(0),
            hud_ready: AtomicBool::new(false),
        });
        let events = Events {
            shared: shared.clone(),
            hud,
            own_pid,
            sink: sink.clone(),
        };
        let link = Link::open(
            sock,
            &[MODIFIERS, "view-focused", "view-mapped"],
            Box::new(events),
        )?;
        let now = link.call("window-rules/get-focused-view", &json!({}))?;
        if let Some(w) = now.get("info").and_then(|v| parse_view(v, &[])) {
            let _ = shared
                .target
                .compare_exchange(0, w.id, Ordering::SeqCst, Ordering::SeqCst);
        }
        let judge = SharedJudge::default();
        let (tx, reports) = mpsc::channel();
        let activity = Activity::start(Box::new(move |round, at| {
            let _ = tx.send((round, at));
        }))
        .inspect_err(|e| super::log(format!("other keys go unnoticed: {e:#}")))
        .ok();
        let (j, l, s) = (judge.clone(), link.clone(), shared.clone());
        std::thread::Builder::new()
            .name("other-keys".into())
            .spawn(move || judge_reports(&reports, &j, &l, &s, &sink))?;
        Ok(Self {
            sock: sock.to_owned(),
            releases: reports_releases(sock),
            link,
            shared,
            activity,
            judge,
            rounds: AtomicU32::new(0),
            roles: Roles::default(),
            bound: Roles::default(),
            taken: BTreeSet::new(),
            held: None,
            user: None,
            odd: BTreeSet::new(),
            refused: BTreeSet::new(),
            news: None,
            config: paths.config(),
            stamp: None,
            looked: Instant::now(),
            dirty: false,
        })
    }

    /// Make Wayfire's binds what this process wants now.
    fn sync(&mut self) -> Result<()> {
        self.dirty = true;
        let want = wanted(&self.bound, &self.taken, self.held.as_ref());
        let have = lock(&self.shared.binds).clone();
        let mut waits = Vec::new();
        for (id, _) in have.iter().filter(|(_, w)| !want.contains(w)) {
            let (tx, rx) = mpsc::channel();
            self.link.post(
                "command/unregister-binding",
                &json!({ "binding-id": id }),
                Wait::Caller(tx),
            )?;
            waits.push((Some(*id), rx));
        }
        for w in want.iter().filter(|w| !have.values().any(|h| h == *w)) {
            let (tx, rx) = mpsc::channel();
            let mut data = json!({ "binding": w.binding });
            if matches!(w.what, What::Up(_)) {
                data["mode"] = "release".into();
            }
            self.link.post(
                "command/register-binding",
                &data,
                Wait::Bind((*w).clone(), tx),
            )?;
            waits.push((None, rx));
        }
        let mut failed = None;
        for (gone, rx) in waits {
            match (Link::wait(&rx), gone) {
                (Ok(v), gone) => match (checked(v), gone) {
                    (Ok(_), Some(id)) => drop(lock(&self.shared.binds).remove(&id)),
                    (Ok(_), None) => {}
                    (Err(e), _) => failed = Some(e),
                },
                // The others would not be answered either; `tick` goes on.
                (Err(e), _) => return Err(e),
            }
        }
        match failed {
            Some(e) => Err(e),
            None => {
                self.dirty = false;
                Ok(())
            }
        }
    }

    /// The roles whose keys are free, and why the others are refused.
    fn allowed(&self, roles: &Roles) -> (Roles, KeyReport) {
        let mut ok = Roles::default();
        let mut report = KeyReport::default();
        for (role, combo) in &roles.0 {
            let alone = Roles(BTreeMap::from([(*role, combo.clone())]));
            let odd = combo.iter().find(|k| self.odd.contains(k));
            let why = if let Some(key) = odd {
                let why = format!(
                    "{} is no modifier key in your keyboard layout (for example a Compose key), and Wayfire would take it away from your apps",
                    key.label()
                );
                Some(Refused::new(Code::NoRelease, why))
            } else if combo.len() > 1 && combo.contains(&HoldKey::RightOption) {
                let why = "Right Alt can only be used on its own on Wayfire";
                Some(Refused::new(Code::Unsupported, why))
            } else if let Some(user) = &self.user {
                wanted(&alone, &BTreeSet::new(), None)
                    .iter()
                    .find_map(|w| clash(user, &w.binding).map(|b| (w, b)))
                    .map(|(w, b)| {
                        let key = match w.what {
                            What::First(k) | What::Up(k) | What::Second(_, k) => k.label(),
                            _ => "the key",
                        };
                        Refused::owned(key, "Wayfire", &b.shown)
                    })
            } else {
                Some(
                    "your Wayfire configuration could not be read"
                        .to_owned()
                        .into(),
                )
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

    fn bind_keys(&mut self) -> KeyReport {
        let (ok, mut report) = self.allowed(&self.roles);
        self.bound = ok;
        if let Err(e) = self.sync() {
            report.fail(&format!("{e:#}"));
            self.bound = Roles::default();
            if let Err(e) = self.sync() {
                super::log(format!("undoing the binds: {e:#}"));
            }
        }
        self.refused = report.refused.keys().copied().collect();
        report
    }

    fn reread(&mut self) -> KeyReport {
        self.stamp = stamp(&self.config);
        self.looked = Instant::now();
        self.user = read_user_binds(&self.sock)
            .inspect_err(|e| super::log(format!("the Wayfire configuration: {e:#}")))
            .ok();
        // Not while a virtual keyboard's keymap is on: then what is known stays.
        let odd = crate::ax::with_deadline(Duration::from_millis(500), || {
            layout::not_modifiers(
                &Conn::connect().ok()?,
                &HoldKey::MODIFIERS.map(HoldKey::code),
            )
            .ok()
        });
        if let Some(odd) = odd {
            self.odd = odd.into_iter().filter_map(HoldKey::from_code).collect();
        }
        self.bind_keys()
    }

    /// Did the hold key that went down at `pressed` change the modifiers? A key
    /// that is none runs the bind too, but then nothing tells its end.
    fn is_modifier(&self, pressed: Instant) -> Result<bool> {
        loop {
            let edges = lock(&self.shared.edges);
            if edges.press.is_none() {
                return Ok(!edges.nothing_changed);
            }
            drop(edges);
            super::check_watch_time(pressed)?;
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Backend for Wayfire {
    fn caps(&self) -> Caps {
        Caps {
            stray: self.activity.is_some(),
            ..caps(self.releases)
        }
    }

    fn set_keys(&mut self, roles: &Roles) -> KeyReport {
        self.roles = roles.clone();
        self.reread()
    }

    fn recheck(&mut self) -> KeyReport {
        self.reread()
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        self.news.take()
    }

    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()> {
        self.unwatch_input();
        self.held = Some(held.clone());
        self.sync().context("the other keys cannot be watched")?;
        if held.iter().all(|k| k.is_modifier()) && !self.is_modifier(pressed)? {
            self.odd.extend(held);
            let (ok, report) = self.allowed(&self.roles);
            self.bound = ok;
            self.refused = report.refused.keys().copied().collect();
            self.news = Some(report);
            self.dirty = true;
            bail!("the key is no modifier in the keyboard layout and is left alone from now on");
        }
        if let Some(a) = &mut self.activity {
            let round = self.rounds.fetch_add(1, Ordering::SeqCst) + 1;
            let last = look(&self.link, &self.shared)?;
            *lock(&self.judge) = Some((
                round,
                Judge {
                    pressed,
                    last,
                    early: false,
                },
            ));
            a.begin(round)?;
        }
        super::check_watch_time(pressed)
    }

    fn unwatch(&mut self) {
        self.unwatch_input();
        if self.held.take().is_some()
            && let Err(e) = self.sync()
        {
            super::log(format!("the binds of a hold: {e:#}"));
        }
    }

    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        let mut ours = BTreeSet::new();
        for key in keys {
            let Some(user) = &self.user else {
                bail!("your Wayfire configuration could not be read");
            };
            match clash(user, taken_name(*key)) {
                Some(b) => notes.push(format!(
                    "{} is bound in your Wayfire configuration ({}) and is left alone",
                    taken_name(*key),
                    b.shown
                )),
                None => drop(ours.insert(*key)),
            }
        }
        if ours != self.taken || self.dirty {
            self.taken = ours;
            self.sync()?;
        }
        Ok(notes)
    }

    fn hud_prepare(&mut self) -> Result<()> {
        self.shared.hud_ready.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()> {
        let outputs = self.link.call("window-rules/list-outputs", &json!({}))?;
        let outputs = parse_outputs(&outputs, |_| None);
        let info = self
            .link
            .call("window-rules/view-info", &json!({ "id": id }))?;
        let view = info.get("info").unwrap_or(&Value::Null);
        let size = rect_of(view.get("geometry")).context("the card has no size")?;
        // By its middle: a card as high as the work area may start above it.
        let middle = |p: i32, len: i32| f64::from(p) + f64::from(len) / 2.0;
        let (cx, cy) = (middle(x, size.width), middle(y, size.height));
        let on = outputs
            .iter()
            .find(|o| o.contains(cx, cy))
            .context("no screen at that place")?;
        let geometry = json!({
            "x": x - on.area.x, "y": y - on.area.y, "width": size.width, "height": size.height,
        });
        let mut data = json!({"id": id, "geometry": geometry, "sticky": true});
        if view.get("output-id").and_then(Value::as_u64) != Some(on.id) {
            data["output_id"] = on.id.into();
        }
        self.link.call("window-rules/configure-view", &data)?;
        // Again: moving to another output puts it among the others.
        self.link
            .call(ON_TOP, &json!({"view_id": id, "state": true}))
            .map(drop)
    }

    fn locked(&self) -> Option<bool> {
        Some(lock_program(&self.sock))
    }

    fn refresh(&mut self, _: Refresh) -> Vec<String> {
        Vec::new()
    }

    /// Nothing to clean up: the binds end with the connection.
    fn set_guard(&mut self, _: records::Process) -> Result<()> {
        Ok(())
    }

    fn tick(&mut self) -> Vec<String> {
        if self.dirty
            && let Err(e) = self.sync()
        {
            super::log(format!("still to do: {e:#}"));
        }
        if self.looked.elapsed() < LOOK_EVERY || self.held.is_some() {
            return Vec::new();
        }
        self.looked = Instant::now();
        if stamp(&self.config) == self.stamp {
            return Vec::new();
        }
        let before = self.refused.clone();
        let mut report = self.reread();
        self.news = Some(report.clone());
        // Only what is new.
        report.refused.retain(|r, _| !before.contains(r));
        report.problems().collect()
    }

    fn shutdown(&mut self) {
        self.unwatch_input();
        self.link.close();
        lock(&self.shared.binds).clear();
    }
}

impl Wayfire {
    fn unwatch_input(&mut self) {
        *lock(&self.judge) = None;
        if let Some(a) = &mut self.activity {
            a.end();
        }
    }
}

impl Drop for Wayfire {
    fn drop(&mut self) {
        self.link.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::hold::parse_combo as combo;
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .map(|(r, n)| (*r, combo(n).unwrap().unwrap()))
                .collect(),
        )
    }

    fn found(sure: bool, vars: &[(&str, &str)]) -> Option<PathBuf> {
        let get = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).into());
        paths(sure, get).map(|p| p.sock)
    }

    #[test]
    fn sessions() {
        let here = [("XDG_RUNTIME_DIR", "/r"), ("WAYLAND_DISPLAY", "wayland-1")];
        let own = Some(PathBuf::from("/r/wayfire-wayland-1-.socket"));
        let with = |more: &[(&'static str, &'static str)]| [&here[..], more].concat();
        assert_eq!(found(false, &here), None, "no sign of Wayfire");
        let set = with(&[("WAYFIRE_SOCKET", "/r/wayfire-wayland-1-.socket")]);
        assert_eq!(found(true, &set), own);
        // A sway inside of Wayfire inherits the variable.
        let outer = with(&[("WAYFIRE_SOCKET", "/r/wayfire-wayland-0-.socket")]);
        assert_eq!(found(true, &outer), None);
        // The plugin was turned on after this program had started, or is off.
        for sign in [
            ("XDG_CURRENT_DESKTOP", "Wayfire;wlroots"),
            ("XDG_CURRENT_DESKTOP", "x:wayfire"),
            ("WAYFIRE_CONFIG_FILE", "/x.ini"),
        ] {
            let vars = with(&[sign]);
            assert_eq!(found(true, &vars), None);
            let want = if sign.1.contains(';') {
                None
            } else {
                own.clone()
            };
            assert_eq!(found(false, &vars), want, "{sign:?}");
        }
    }

    #[test]
    fn views_and_outputs() {
        // As 0.11 writes them; 0.10 has whole numbers.
        let outputs = parse_outputs(
            &json!([
                {"id": 1, "name": "A", "geometry": {"x": 0, "y": 0, "width": 1280, "height": 720},
                 "workarea": {"x": 0, "y": 30, "width": 1280, "height": 690}},
                {"id": 3, "name": "B",
                 "geometry": {"x": 1280.0, "y": 0.0, "width": 1000.0, "height": 700.0},
                 "workarea": {"x": 0.0, "y": 30.0, "width": 1000.0, "height": 670.0}},
            ]),
            |n| (n == "B").then_some(1.5),
        );
        assert_eq!(outputs[1].workarea.unwrap().x, 1280);
        assert!(outputs[1].contains(1280.0, 0.0) && !outputs[0].contains(1280.0, 0.0));
        let mut v = json!({
            "id": 5, "pid": 278, "title": "nil", "app-id": "foot", "role": "toplevel",
            "mapped": true, "output-id": 3,
            "geometry": {"x": 10.0, "y": 20.5, "width": 296.0, "height": 194.0},
            "base-geometry": {"x": 14.0, "y": 54.0, "width": 288.0, "height": 156.0},
        });
        let w = parse_view(&v, &outputs).unwrap();
        assert_eq!((w.id, w.pid, w.scale), (5, Some(278), 1.5));
        assert_eq!((w.rect.unwrap().x, w.rect.unwrap().y), (1290, 21));
        assert_eq!(w.content.unwrap().y, 54, "inside Wayfire's frame");
        assert_eq!(w.title, "");
        assert_eq!(w.workarea, outputs[1].workarea);
        // A window with its own shadow.
        v["base-geometry"] = json!({"x": -16.0, "y": -3.0, "width": 348.0, "height": 246.0});
        let w = parse_view(&v, &outputs).unwrap();
        assert_eq!(w.content, w.rect);
        v["mapped"] = false.into();
        assert_eq!(parse_view(&v, &outputs), None);
        let panel = json!({"id": 6, "role": "desktop-environment", "mapped": true});
        assert_eq!(parse_view(&panel, &outputs), None);
        assert_eq!(focus_of(&json!({"view": panel})), Focus::None);
        assert_eq!(focus_of(&json!({ "view": null })), Focus::None, "locked");
        assert_eq!(focus_of(&json!({ "view": v })), Focus::Window(5));
    }

    #[test]
    fn binds_for_roles_and_taken_keys() {
        let r = roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
        ]);
        let names = |taken: &[SwallowKey], held: Option<&str>| -> Vec<String> {
            let held = held.map(|h| combo(h).unwrap().unwrap());
            let w = wanted(&r, &taken.iter().copied().collect(), held.as_ref());
            // Never the same bind for two purposes.
            let all: BTreeSet<_> = w.iter().map(|w| w.binding.clone()).collect();
            assert_eq!(all.len(), w.len());
            all.into_iter().collect()
        };
        let base = names(&[], None);
        assert_eq!(
            base,
            [
                "<ctrl> KEY_RIGHTSHIFT",
                "<shift> KEY_RIGHTCTRL",
                "KEY_RIGHTCTRL",
                "KEY_RIGHTSHIFT"
            ]
        );
        let held = names(
            &[
                SwallowKey::Escape,
                SwallowKey::Return,
                SwallowKey::CtrlReturn,
            ],
            Some("right-control"),
        );
        for b in [
            "KEY_ESC",
            "<ctrl> KEY_ESC",
            "<ctrl> KEY_ENTER",
            "<ctrl> KEY_CAPSLOCK",
        ] {
            assert!(held.contains(&b.to_owned()), "{b}");
        }
        assert!(!held.contains(&"<ctrl> KEY_RIGHTCTRL".to_owned()), "itself");
        let held = combo("right-control").unwrap().unwrap();
        let all = wanted(&Roles::default(), &BTreeSet::new(), Some(&held));
        let twins = all.iter().filter(|w| w.what == What::Twin);
        let twins: Vec<&str> = twins.map(|w| &*w.binding).collect();
        assert_eq!(twins, ["<ctrl> KEY_LEFTCTRL"]);
        let both = names(&[], Some("right-shift+right-control"));
        assert!(both.contains(&"<ctrl> <shift> KEY_LEFTALT".to_owned()));
        assert!(base.iter().all(|b| both.contains(b)));
    }

    #[test]
    fn binds_of_the_user() {
        let mut b = Vec::new();
        let list = json!([["ptt", "wtype KEY_ESC now", "<ctrl><shift> KEY_RIGHTCTRL"]]);
        binds_in("command", "release_bindings", &list, &mut b);
        binds_in(
            "core",
            "x",
            &json!("<super> KEY_Q|BTN_LEFT | KEY_ESC"),
            &mut b,
        );
        binds_in("vswipe", "y", &json!("swipe up 3"), &mut b);
        binds_in("core", "z", &json!(3), &mut b);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].shown, "[command] ptt");
        assert!(clash(&b, "<shift> <ctrl> KEY_RIGHTCTRL").is_some());
        assert!(clash(&b, "KEY_RIGHTCTRL").is_none());
        assert_eq!(clash(&b, "KEY_ESC").unwrap().shown, "[core] x");
    }

    #[test]
    fn the_release_is_the_change_no_bind_explains() {
        let mut e = Edges::default();
        assert_eq!(e.changed(), None, "nothing is held");
        let n = e.press(HoldKey::RightControl);
        assert_eq!(e.changed(), None, "its own");
        e.settled(n);
        assert!(e.press.is_none() && !e.nothing_changed);
        let n = e.expect();
        assert_eq!(e.changed(), None, "Left Shift");
        e.settled(n);
        assert_eq!(e.changed(), Some(KeyEvent::Release));
        assert_eq!(e.changed(), None, "once");
        // Another key that changes nothing.
        let n = e.press(HoldKey::RightControl);
        e.changed();
        e.settled(n);
        let n = e.expect();
        e.settled(n);
        assert_eq!(e.changed(), Some(KeyEvent::Release));
        // Two binds before the first answer.
        let first = e.press(HoldKey::RightControl);
        assert_eq!(e.changed(), None);
        let second = e.expect();
        e.settled(first);
        assert_eq!(e.changed(), None, "that of the second one");
        e.settled(second);
        assert_eq!(e.changed(), Some(KeyEvent::Release));
        // A Compose key.
        let n = e.press(HoldKey::RightOption);
        assert!(e.press.is_some(), "not known yet");
        e.settled(n);
        assert!(e.press.is_none() && e.nothing_changed);
    }

    #[test]
    fn what_counts_as_another_key() {
        let t = Instant::now();
        let at = |x: f64, seen: u64| Look {
            seen,
            pointer: (x, 0.0),
        };
        let mut j = Judge {
            pressed: t,
            last: at(0.0, 1),
            early: false,
        };
        assert!(!j.is_key(t + MS(100), 1, at(0.0, 1)), "a key of before");
        assert!(
            !j.is_key(t + MS(300), 1, at(0.0, 2)),
            "a bind or a modifier"
        );
        assert!(!j.is_key(t + MS(400), 9, at(5.0, 2)), "the pointer moved");
        assert!(!j.is_key(t + MS(500), 9, at(5.0, 2)), "against the edge");
        assert!(j.is_key(t + MS(600), 2, at(5.0, 2)));
        // Right Ctrl + C, typed quickly.
        j.early = false;
        assert!(!j.is_key(t + MS(60), 1, at(5.0, 2)));
        assert!(j.is_key(t + MS(100), 1, at(5.0, 2)));
    }

    #[test]
    fn plugin_lists() {
        let on = |s: &str| configured_plugins(s).map(|p| p.join(" "));
        assert_eq!(
            on("[core]\nplugins = \\\n  ipc \\\n  command # x\nx = 1\n"),
            Some("ipc command".into())
        );
        assert_eq!(on("[other]\nplugins = a\n"), None);
        assert_eq!(on("#[core]\n# plugins = a\n[core]\n"), None);
        assert!(DEFAULT_PLUGINS.split(' ').any(|p| p == "command"));
        let s = plugin_step(Path::new("/x/it's.ini"), &["ipc", "ipc-rules"], true);
        assert!(s.command.unwrap().ends_with(r"'/x/it'\''s.ini'"));
        assert!(!s.run && s.text.contains("\"ipc ipc-rules\""));
    }

    #[test]
    fn the_active_layout() {
        let state = |n: usize, on: u64| {
            let names: Vec<String> = (0..n).map(|i| i.to_string()).collect();
            json!({"possible-layouts": names, "layout-index": on})
        };
        assert_eq!(active_layout("us,ru", &state(2, 1)), Some(1));
        assert_eq!(active_layout("us,ru", &state(1, 0)), None, "our own keymap");
        assert_eq!(active_layout("us", &json!({"possible-layouts": []})), None);
    }

    #[test]
    fn texts_for_users() {
        let old = caps(false).hold_keys.classes;
        assert!(!old.contains_key("function") && old["left-modifier"] == "alone-taken");
        let c = caps(true);
        assert_eq!(c.hold_keys.classes["function"], "taken");
        assert!(c.notes.iter().all(|n| n.ends_with('.') && n.is_ascii()));
        assert!(c.setup.is_empty());
    }

    #[test]
    fn a_function_key_has_a_bind_for_its_release() {
        let r = roles(&[(Role::Dictate, "f8"), (Role::Card, "right-option")]);
        let all: Vec<Want> = wanted(&r, &BTreeSet::new(), None).into_iter().collect();
        let f8: Vec<What> = all
            .iter()
            .filter(|w| w.binding == "KEY_F8")
            .map(|w| w.what)
            .collect();
        // In this order: nothing runs after the second one.
        assert_eq!(f8, [What::First(HoldKey::F(8)), What::Up(HoldKey::F(8))]);
        // No other bind runs while it is down, so there are none.
        let held = combo("f8").unwrap().unwrap();
        let more = wanted(&r, &BTreeSet::from([SwallowKey::Escape]), Some(&held));
        assert_eq!(more.len(), all.len() + 1);

        let mut e = Edges::default();
        let n = e.press(HoldKey::ScrollLock);
        assert_eq!(e.changed(), None, "Scroll Lock itself");
        e.settled(n);
        assert_eq!(e.changed(), Some(KeyEvent::Stray), "Left Shift");
        assert!(e.up());
        assert_eq!(e.changed(), None);
        assert!(!e.up(), "once");
        let n = e.press(HoldKey::F(8));
        e.settled(n);
        assert_eq!(e.changed(), Some(KeyEvent::Stray));
    }
}
