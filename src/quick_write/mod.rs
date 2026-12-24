//! `quick-write`: the desktop side of Claude Desktop's Quick write
//! ("Dictate anywhere") on Wayland, for one app run.
//!
//! JSON lines ([`proto`]), requests on stdin, events and responses on stdout,
//! diagnostics on stderr (never dictated or selected text). Threads:
//!
//! - main: hold keys, key swallowing, HUD placement, all compositor state;
//! - compositor events ([`backend::Raw`]), stdin, stdout, signals: one each;
//! - worker: requests that wait for other programs (probe, paste, clipboard,
//!   text), in the order they came;
//! - clipboard: serves the selection while this process owns it.
//!
//! Ends on stdin EOF, `quit`, SIGTERM / SIGINT / SIGHUP, the death of
//! `--own-pid`, a panic, a closed stdout or stderr, or the compositor's exit, and on
//! each of them removes everything it added to the compositor.

mod activity;
pub mod backend;
mod clipboard;
mod guard;
pub mod hold;
mod hypr;
mod hypr_conf;
mod key_names;
mod lease;
mod lockers;
mod niri;
mod niri_conf;
mod probe;
pub mod proto;
mod records;
mod strays;
mod sway;
mod umbriel;
mod wayfire;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use self::backend::{Backend, HudMatch, KeyReport, Raw, Refresh, Win, Windows};
use self::clipboard::Clipboard;
use self::hold::KeyEvent;
use self::hold::{Class, Do, HoldMachine, Roles, parse_combo};
use self::proto::{
    Caps, Code, Event, FocusTarget, HoldKeys, HudAction, Refused, Request, Role, Setup, SwallowKey,
    WireRect,
};
use crate::abort::Session;
use crate::conn::{Conn, Globals};
use crate::input::layout::{self, Layouts};
use crate::output::Rect;

pub use self::niri::signal;

/// Nobody reads stderr any more: the app is gone.
static STDERR_CLOSED: AtomicBool = AtomicBool::new(false);

pub(crate) fn log(msg: impl std::fmt::Display) {
    // Not `eprintln!`: that panics when nobody reads stderr any more.
    if let Err(e) = writeln!(std::io::stderr(), "wlroots-bridge quick-write: {msg}")
        && e.kind() == std::io::ErrorKind::BrokenPipe
    {
        STDERR_CLOSED.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct QuickWriteArgs {
    /// The app's main process: its windows are "own", and this process ends with it.
    #[arg(long)]
    pub own_pid: u32,
    /// Exact window title of the Quick write card.
    #[arg(long)]
    pub hud_title: String,
    /// Exact app id of the app's windows (profiles: `com.anthropic.Claude-<name>`).
    #[arg(long, default_value = "com.anthropic.Claude")]
    pub app_id: String,
    /// Keep the desktop's accessibility switch on while this process runs, so
    /// that fields of Qt apps can be read; put back on exit.
    #[arg(long)]
    pub ax_lease: bool,
    /// Internal: be the guard of this process.
    #[arg(long, hide = true)]
    pub guard_of: Option<records::Process>,
}

/// Split `quick-write` arguments into those this build knows and the rest. A
/// newer app may pass options for other desktops; they must not end the child.
fn known_args(args: impl Iterator<Item = OsString>) -> (Vec<OsString>, Vec<OsString>) {
    use clap::Args;
    let known = QuickWriteArgs::augment_args(clap::Command::new("quick-write"));
    let mut args = args.peekable();
    let (mut keep, mut dropped) = (Vec::new(), Vec::new());
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        let name = text
            .strip_prefix("--")
            .map(|t| t.split('=').next().unwrap_or(t));
        let option = known
            .get_arguments()
            .find(|a| name.is_some() && a.get_long() == name);
        if option.is_some() || text == "--help" || text == "-h" {
            keep.push(arg);
            if option.is_some_and(|o| o.get_action().takes_values()) && !text.contains('=') {
                keep.extend(args.next());
            }
        } else {
            dropped.push(arg);
            // Its value, when it has one.
            if name.is_some() && !text.contains('=') {
                dropped.extend(args.next_if(|a| !a.to_string_lossy().starts_with("--")));
            }
        }
    }
    (keep, dropped)
}

/// The process arguments for clap: as they are, except that unknown
/// `quick-write` options are left out.
pub fn command_line() -> Vec<OsString> {
    let mut args = std::env::args_os();
    let mut out: Vec<OsString> = args.by_ref().take(2).collect();
    if out.get(1).is_none_or(|c| c != "quick-write") {
        out.extend(args);
        return out;
    }
    let (keep, dropped) = known_args(args);
    if !dropped.is_empty() {
        log(format!("ignoring unknown arguments {dropped:?}"));
    }
    out.extend(keep);
    out
}

/// How often the parent is checked, and the focus while Quick write is in use.
const IDLE_TICK: Duration = Duration::from_millis(1000);
const BUSY_TICK: Duration = Duration::from_millis(400);
/// How often the session lock is read while nothing is going on.
const LOCK_POLL: Duration = Duration::from_secs(3);
/// The app asks for the swallowed keys again every 10 s while a card is up. An
/// app that stopped answering must not keep Enter and Escape.
const SWALLOW_AGE: Duration = Duration::from_secs(30);
/// How long the keys stay free for a recording (`pause-keys`) when nobody says
/// that it is over: the recording limit of the settings page.
const PAUSE_AGE: Duration = Duration::from_secs(60);
/// How long the start may take. The app gives up after 5 s.
const START_LIMIT: Duration = Duration::from_secs(4);
/// How long `focus` waits for a card that was only just shown.
const HUD_WAIT: Duration = Duration::from_millis(500);
/// A paste asked for longer ago than this is not done: the app stops waiting
/// after 3 s and may have put the user's clipboard back.
const PASTE_AGE: Duration = Duration::from_millis(2500);
/// How long the virtual keyboard stays after Ctrl+V.
const KEYMAP_STAYS: Duration = Duration::from_millis(100);
const FLUSH_WAIT: Duration = Duration::from_millis(1000);

enum Msg {
    /// A request and when it was read.
    Line(String, Instant),
    Eof,
    Signal,
    /// With the number of the `activate` it belongs to.
    Raw(Raw, Instant, u32),
    Panicked,
    StdoutClosed,
}

/// Why the main loop ended.
#[derive(Debug, PartialEq)]
enum Exit {
    Asked,
    Failed(String),
}

// ------------------------------------------------------------------ output

/// Lines go through a queue and their own thread, so a reader that stalls
/// never blocks the main loop or the cleanup.
#[derive(Clone)]
struct Out(Sender<Line>);

enum Line {
    Json(Value),
    Flush(Sender<()>),
}

impl Out {
    fn start(on_closed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Line>();
        std::thread::Builder::new()
            .name("stdout".into())
            .spawn(move || {
                for line in rx {
                    match line {
                        Line::Json(v) => {
                            let mut out = std::io::stdout().lock();
                            if writeln!(out, "{v}").and_then(|()| out.flush()).is_err() {
                                on_closed();
                                return;
                            }
                        }
                        Line::Flush(done) => drop(done.send(())),
                    }
                }
            })?;
        Ok(Self(tx))
    }

    fn event(&self, e: &Event) {
        let _ = self.0.send(Line::Json(e.to_value()));
    }

    fn respond(&self, id: &Value, r: Result<Value>) {
        let r = r.map_err(|e| format!("{e:#}"));
        let _ = self.0.send(Line::Json(proto::response(id, &r)));
    }

    fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.0.send(Line::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(FLUSH_WAIT);
        }
    }
}

/// One line before [`Out`] is there. Not `println!`: that panics when nobody
/// reads any more.
fn say(e: &Event) {
    let _ = writeln!(std::io::stdout(), "{}", e.to_value());
}

// ----------------------------------------------------------------- process

/// Route SIGTERM, SIGINT and SIGHUP to a thread. Must run before any other
/// thread starts, so that all of them inherit the blocked mask.
fn watch_signals(tx: Sender<Msg>) -> std::io::Result<()> {
    // SAFETY: plain sigset calls on a local set.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        set
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut sig = 0;
            // SAFETY: waits for the blocked signals of `set`.
            while unsafe { libc::sigwait(&set, &mut sig) } == 0 {
                if tx.send(Msg::Signal).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Start time of a running process, to notice its end and a reused pid.
fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?;
    let start = fields.nth(18)?.parse().ok()?;
    (!matches!(state, "Z" | "X")).then_some(start)
}

// ------------------------------------------------------------------ worker

/// There while the process is active.
type SharedClipboard = Arc<Mutex<Option<Arc<Clipboard>>>>;

/// Those of the running `activate`.
type SharedHolds = Arc<Mutex<lease::Holds>>;

fn holds_of(shared: &SharedHolds) -> lease::Holds {
    shared.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Requests that wait for other programs, one after the other.
struct Worker {
    windows: Arc<dyn Windows>,
    clipboard: SharedClipboard,
    own_pid: u32,
    hud: HudMatch,
    target: Arc<AtomicU64>,
    round: SharedRound,
    keymaps: Arc<Keymaps>,
    holds: SharedHolds,
}

/// The user's keyboard layouts. An input method such as fcitx5 types through a
/// virtual keyboard: after a paste the seat has our own tiny keymap until the
/// next key press, and that one does not tell.
#[derive(Default)]
struct Keymaps {
    /// From the last real keymap, with the number of reloads at that time.
    known: Mutex<Option<(u32, Layouts)>>,
    /// Layouts are configuration.
    reloads: AtomicU32,
}

impl Keymaps {
    fn get(&self, read: impl FnOnce() -> Result<Layouts>) -> Result<Layouts> {
        let now = self.reloads.load(Ordering::SeqCst);
        let mut known = self.known.lock().unwrap_or_else(|p| p.into_inner());
        match read() {
            Ok(l) => {
                *known = Some((now, l.clone()));
                Ok(l)
            }
            Err(e) => match &*known {
                Some((n, l)) if *n == now => Ok(l.clone()),
                _ => Err(e),
            },
        }
    }

    fn is_known(&self) -> bool {
        let known = self.known.lock().unwrap_or_else(|p| p.into_inner());
        matches!(&*known, Some((n, _)) if *n == self.reloads.load(Ordering::SeqCst))
    }

    fn reloaded(&self) {
        self.reloads.fetch_add(1, Ordering::SeqCst);
    }
}

/// `Err`: no key was pressed; why, in a few words.
type Pasted = Result<(), &'static str>;
const OTHER_WINDOW: &str = "another window is active";
const TOO_LATE: &str = "it took too long";
const PASSWORD: &str = "a password field has the keyboard";

/// Why the keys of a paste must not go out now. The field comes first: asking
/// the application takes the longest, and window and lock are looked at after it,
/// right before the keys. A field that does not answer stops nothing.
fn wrong_target(
    windows: &dyn Windows,
    hwnd: u64,
    is_password: impl FnOnce(&Win) -> bool,
) -> Option<&'static str> {
    let target = || {
        let now = windows.focused().ok().flatten();
        now.filter(|w| w.id == hwnd)
    };
    let Some(win) = target() else {
        return Some(OTHER_WINDOW);
    };
    if is_password(&win) {
        return Some(PASSWORD);
    }
    if windows.locked() == Some(true) {
        return Some("the screen is locked");
    }
    target().is_none().then_some(OTHER_WINDOW)
}

/// The running `activate`, 0 for none.
type SharedRound = Arc<AtomicU32>;

/// Who decides about a paste: the thread that is about to press the keys, or
/// the one that stops waiting for it. The first one wins.
#[derive(Default)]
struct Decision(AtomicU8);

impl Decision {
    const SENT: u8 = 1;
    const DROPPED: u8 = 2;

    fn take(&self, what: u8) -> bool {
        self.0
            .compare_exchange(0, what, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

impl Worker {
    fn clipboard(&self) -> Result<Arc<Clipboard>> {
        let now = self.clipboard.lock().unwrap_or_else(|p| p.into_inner());
        now.clone()
            .ok_or_else(|| anyhow!("no clipboard access on this desktop"))
    }

    fn run(&self, req: Request, asked: Instant, round: u32) -> Result<Value> {
        // Left over from before a `deactivate`.
        if !matches!(req, Request::Probe) && self.round.load(Ordering::SeqCst) != round {
            bail!("not active any more");
        }
        Ok(match req {
            Request::Probe => {
                // The first probe follows the hold key: a real keyboard's.
                if round != 0 && !self.keymaps.is_known() {
                    let k = self.keymaps.clone();
                    crate::ax::with_deadline(Duration::from_millis(200), move || {
                        let conn = Conn::connect().ok()?;
                        k.get(|| layout::layouts(&conn)).ok()
                    });
                }
                let target = self.target.load(Ordering::SeqCst);
                probe::probe(
                    &self.windows,
                    self.own_pid,
                    &self.hud,
                    target,
                    &holds_of(&self.holds),
                )?
            }
            Request::Paste { hwnd } => match self.paste(hwnd, asked, round)? {
                Ok(()) => json!({ "pasted": true }),
                Err(why) => json!({ "pasted": false, "reason": why }),
            },
            Request::ClipRead => {
                let c = self.clipboard()?.read()?;
                let mut out = json!({ "items": c.items });
                if c.incomplete {
                    out["incomplete"] = true.into();
                }
                out
            }
            Request::ClipReadText => json!({ "text": self.clipboard()?.read_text()? }),
            Request::ClipHas { format } => json!({ "has": self.clipboard()?.has(&format)? }),
            Request::ClipWrite { items, markers } => {
                self.clipboard()?.write(&items, &markers)?;
                proto::empty()
            }
            Request::ClipClear => {
                self.clipboard()?.clear()?;
                proto::empty()
            }
            Request::ReadWindow { hwnd, pid } => self.read_window(hwnd, pid)?,
            Request::TrimSelection { text } => {
                if let Some(r) = probe::focused_request(&*self.windows)
                    && !cu_atspi::blocking::trim_selection(&r, &text)
                {
                    log("trim-selection: the selection was not changed");
                }
                proto::empty()
            }
            Request::LastResult { text, select } => {
                let hit = probe::focused_request(&*self.windows)
                    .is_some_and(|r| cu_atspi::blocking::text_before_caret(&r, &text, select));
                json!({ "match": hit })
            }
            _ => bail!("not a worker request"),
        })
    }

    /// Ctrl+V into `hwnd`. Everything slow comes first; the last thing before
    /// the keys is to see that they still go where they should. On its own
    /// thread, because Wayland calls have no time limit of their own. A reason
    /// is only given when no key was and will be sent.
    fn paste(&self, hwnd: u64, asked: Instant, round: u32) -> Result<Pasted> {
        let windows = self.windows.clone();
        if !matches!(windows.focused()?, Some(w) if w.id == hwnd) {
            return Ok(Err(OTHER_WINDOW));
        }
        let decision = Arc::new(Decision::default());
        let (mine, now) = (decision.clone(), self.round.clone());
        let keymaps = self.keymaps.clone();
        let paste = move || -> Result<Pasted> {
            let conn = Conn::connect()?;
            // A wrong guess would press another shortcut.
            let at = match keymaps.get(|| layout::layouts(&conn)) {
                Ok(l) => match l.paste_key(windows.position_layout()) {
                    Ok(at) => at,
                    Err(why) => return Ok(Err(why)),
                },
                // sway has no keymap to tell after a virtual keyboard has gone,
                // until a key gets as far as an application: one that is taken,
                // like F8 as hold key, does not.
                Err(_) if !windows.position_matters() => layout::STANDARD_V,
                Err(e) => {
                    log(format!("which key is V: {e:#}"));
                    return Ok(Err("the keyboard layout could not be read"));
                }
            };
            let mut why = TOO_LATE;
            let still_right = || {
                let no = if asked.elapsed() >= PASTE_AGE {
                    Some(TOO_LATE)
                } else if let Some(no) = wrong_target(&*windows, hwnd, probe::is_password) {
                    Some(no)
                } else if now.load(Ordering::SeqCst) != round {
                    Some("not active any more")
                } else {
                    (asked.elapsed() >= PASTE_AGE || !mine.take(Decision::SENT)).then_some(TOO_LATE)
                };
                why = no.unwrap_or(why);
                no.is_none()
            };
            let sent = crate::input::keyboard::key_sequence_if(
                &conn,
                "ctrl+v",
                None,
                Some(at),
                still_right,
            )?;
            if sent.is_none() {
                return Ok(Err(why));
            }
            // Our keymap goes with the connection. An app that reads the
            // keys only after that finds no V in a Russian keymap.
            std::thread::sleep(KEYMAP_STAYS);
            Ok(Ok(()))
        };
        let left = PASTE_AGE.saturating_sub(asked.elapsed());
        match crate::ax::with_deadline(left, move || Some(paste())) {
            Some(Err(e)) if !decision.take(Decision::DROPPED) => {
                log(format!("after the keys: {e:#}"));
                Ok(Ok(()))
            }
            Some(r) => r,
            // Too late to matter, but the keys are on their way.
            None if !decision.take(Decision::DROPPED) => Ok(Ok(())),
            None => Ok(Err(TOO_LATE)),
        }
    }

    /// `null` unless `hwnd` is still a window of `pid` that the accessibility
    /// bus knows under the same title.
    fn read_window(&self, hwnd: u64, pid: Option<u32>) -> Result<Value> {
        let win = self
            .windows
            .by_id(hwnd)?
            .filter(|w| w.pid.is_some() && (pid.is_none() || pid == w.pid));
        let Some(win) = win else {
            return Ok(Value::Null);
        };
        let text = cu_atspi::blocking::window_text(&cu_atspi::FocusRequest {
            pid: win.pid,
            title: Some(win.title.clone()),
            deadline_ms: None,
        })
        .filter(|t| cu_atspi::window::same_title(&t.title, &win.title));
        Ok(text.map_or(Value::Null, |t| json!({"title": win.title, "text": t.text})))
    }
}

/// A request for the worker: its id, when it was read, and in which round.
type Job = (Value, Request, Instant, u32);

fn start_worker(worker: Worker, out: Out) -> std::io::Result<Sender<Job>> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("worker".into())
        .spawn(move || {
            for (id, req, asked, round) in rx {
                out.respond(&id, worker.run(req, asked, round));
            }
        })?;
    Ok(tx)
}

// --------------------------------------------------------------------- HUD

/// Where the HUD belongs while it is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    owner: Option<u64>,
    rect: Option<WireRect>,
    clicks: bool,
}

/// Top left corner for a HUD window: `rect` as asked (physical px at
/// `scale`), else bottom centre of the usable area.
fn hud_position(hud: Rect, area: Option<Rect>, scale: f64, rect: Option<WireRect>) -> (i32, i32) {
    match (rect, area) {
        (Some(r), _) => ((r.x / scale).round() as i32, (r.y / scale).round() as i32),
        (None, Some(a)) => (a.x + (a.width - hud.width) / 2, a.y + a.height - hud.height),
        (None, None) => (hud.x, hud.y),
    }
}

// --------------------------------------------------------------- main loop

struct App {
    desktop: Desktop,
    /// [`Idle`] until `activate`.
    backend: Box<dyn Backend>,
    /// Number of `activate` requests; `None` while only looking.
    round: Option<u32>,
    rounds: u32,
    clipboard: SharedClipboard,
    lease: Option<lease::Lease>,
    /// Told of every hold that begins.
    holds: SharedHolds,
    /// It could not be given back yet: `tick` does it.
    lease_left: bool,
    /// [`Self::round`] for the worker.
    shared_round: SharedRound,
    keymaps: Arc<Keymaps>,
    /// For the backend's events.
    tx: Sender<Msg>,
    windows: Arc<dyn Windows>,
    machine: HoldMachine,
    /// Every role that was asked for, bound or not.
    asked: Roles,
    /// The last answer about them, and the roles without a key in it.
    keys: Value,
    off: BTreeSet<Role>,
    /// No key is bound until then ([`PAUSE_AGE`]).
    paused: Option<Instant>,
    out: Out,
    worker: Sender<Job>,
    own_pid: u32,
    own_start: Option<u64>,
    hud: HudMatch,
    /// Last `active` line.
    active: Option<(u64, bool)>,
    /// The card's owner, else the last window that had focus; for the worker.
    target: Arc<AtomicU64>,
    placement: Option<Placement>,
    /// A `focus` request that waits for the card to appear.
    waiting_focus: Option<(Value, Instant)>,
    /// Keys this app asked to take. Other profiles' keys are reported here too.
    swallowing: BTreeSet<SwallowKey>,
    /// When it asked last.
    swallow_asked: Instant,
    /// Down, not yet up: the key, and as what it was reported.
    swallow_down: BTreeMap<SwallowKey, SwallowKey>,
    /// When another key ended the last hold.
    spoiled: Option<Instant>,
    /// Complete with `clipboard` and `field`; the rest comes from the backend.
    caps: Caps,
    swallow_notes: Vec<String>,
    /// Last `locked` line; `None` before the first.
    locked: Option<bool>,
    lock_read: Instant,
    /// What the guard is started with.
    args: QuickWriteArgs,
    guard: Option<guard::Guard>,
}

impl App {
    fn apply(&mut self, todo: Vec<Do>) {
        self.apply_since(todo, Instant::now());
    }

    /// `at`: when the key event behind `todo` happened.
    fn apply_since(&mut self, todo: Vec<Do>, at: Instant) {
        for d in todo {
            match d {
                Do::Emit(e) => {
                    if matches!(e, Event::Hold { down: true, .. }) {
                        holds_of(&self.holds).begin();
                    }
                    self.out.event(&e);
                }
                Do::Watch(held) => {
                    if let Err(e) = self.backend.watch(&held, at) {
                        // Its end could be missed: no hold rather than one
                        // that never ends.
                        self.problem(format!("this key press was ignored: {e:#}"));
                        let undo = self.machine.cancel();
                        return self.apply(undo);
                    }
                }
                Do::Unwatch => self.backend.unwatch(),
            }
        }
    }

    fn problem(&self, msg: impl Into<String>) {
        self.out.event(&Event::Error { msg: msg.into() });
    }

    /// The active window (0: none), and whether it is the HUD.
    fn read_active(&self) -> (u64, bool) {
        match self.windows.focused() {
            Ok(Some(w)) => (w.id, self.hud.is_hud(&w, self.own_pid)),
            Ok(None) => (0, false),
            Err(e) => {
                log(format!("active window: {e:#}"));
                (0, false)
            }
        }
    }

    /// Report the active window when it changed.
    fn update_active(&mut self) {
        let mut now = self.read_active();
        if now.1
            && self
                .backend
                .hud_took_focus(self.target.load(Ordering::SeqCst))
        {
            now = self.read_active();
        }
        if self.active != Some(now) {
            self.active = Some(now);
            if let (hwnd @ 1.., false) = now {
                self.target.store(hwnd, Ordering::SeqCst);
            }
            self.out.event(&Event::Active {
                hwnd: now.0,
                hud: now.1,
            });
            // A lock screen shows up as "no window".
            if now.0 == 0 {
                self.check_lock();
            }
        }
    }

    /// Report the session lock where the compositor tells it. A locked
    /// session ends a running hold.
    fn check_lock(&mut self) {
        self.lock_read = Instant::now();
        let tells = self.backend.tells_lock();
        if !tells && !self.busy() && self.locked != Some(true) {
            return;
        }
        let now = self.backend.locked();
        // Without the compositor's word only the end of a lock is news.
        let news = tells || now == Some(true) || self.locked == Some(true);
        if let Some(locked) = now
            && news
            && self.locked != now
        {
            self.locked = now;
            if locked {
                let todo = self.machine.reset();
                self.apply(todo);
            }
            self.out.event(&Event::Locked { locked });
        }
    }

    fn hud_window(&self) -> Result<Option<Win>> {
        Ok(self
            .windows
            .list()?
            .into_iter()
            .find(|w| self.hud.is_hud(w, self.own_pid)))
    }

    /// Put the HUD where it belongs, if it is there and should be shown.
    fn place_hud(&mut self) -> Result<()> {
        let Some(p) = self.placement else {
            return Ok(());
        };
        let wins = self.windows.list()?;
        let Some(hud) = wins.iter().find(|w| self.hud.is_hud(w, self.own_pid)) else {
            return Ok(());
        };
        let Some(rect) = hud.rect else {
            return Ok(());
        };
        // Without an owner: the pointer's screen, else the one the compositor
        // opened it on, which is the one in use.
        let owner = p.owner.and_then(|id| wins.iter().find(|w| w.id == id));
        let (area, scale) = match (owner, self.windows.pointer_area()) {
            (Some(w), _) => (w.workarea, w.scale),
            (None, Some((area, scale))) => (Some(area), scale),
            (None, None) => (hud.workarea, hud.scale),
        };
        let (x, y) = hud_position(rect, area, scale, p.rect);
        self.backend.hud_place(hud.id, x, y)
    }

    /// What a taken key is for the app. The Ctrl of Ctrl+Return can be the hold
    /// key: during a hold it is no modifier, so that is Return.
    fn taken_as(&self, key: SwallowKey, at: Instant) -> Option<SwallowKey> {
        /// One key event arrives as a stray and as a taken key.
        const SAME_KEY: Duration = Duration::from_millis(50);
        let just = |t: Instant| at.saturating_duration_since(t) < SAME_KEY;
        let holding = self.machine.in_hold() || self.spoiled.is_some_and(just);
        let asked = |k: &SwallowKey| self.swallowing.contains(k);
        match key {
            SwallowKey::CtrlReturn if holding => Some(SwallowKey::Return).filter(asked),
            SwallowKey::CtrlReturn => [key, SwallowKey::Return].into_iter().find(asked),
            _ => Some(key).filter(asked),
        }
    }

    fn raw(&mut self, raw: Raw, at: Instant) -> Option<Exit> {
        match raw {
            Raw::Key(k) => {
                if k == KeyEvent::Stray && self.machine.in_hold() {
                    self.spoiled = Some(at);
                }
                let todo = self.machine.event(k, at);
                self.apply_since(todo, at);
            }
            Raw::OtherBind => {
                let todo = self.machine.event(KeyEvent::Stray, at);
                self.apply(todo);
            }
            Raw::Swallowed(key, down) => {
                if !down {
                    if let Some(key) = self.swallow_down.remove(&key) {
                        self.out.event(&Event::Swallowed { key, down });
                    }
                } else if let Some(name) = self.taken_as(key, at)
                    && self.swallow_down.insert(key, name).is_none()
                {
                    self.out.event(&Event::Swallowed { key: name, down });
                }
            }
            Raw::Focus => self.update_active(),
            Raw::Mapped => {
                if let Err(e) = self.place_hud() {
                    self.problem(format!("placing the card: {e:#}"));
                }
                self.settle_focus();
            }
            Raw::Refresh(what) => {
                if what == Refresh::Reload {
                    self.keymaps.reloaded();
                    let todo = self.machine.reset();
                    self.apply(todo);
                }
                for p in self.backend.refresh(what) {
                    self.problem(p);
                }
                self.report_news();
            }
            Raw::Lost(why) => return Some(Exit::Failed(why)),
        }
        None
    }

    fn set_keys(&mut self, talk: &str, card: &str, dictate: &str) -> Value {
        let classes = self.backend.caps().hold_keys.classes;
        let desktop = self.desktop.title();
        let mut roles = Roles::default();
        let mut refused: BTreeMap<Role, Refused> = BTreeMap::new();
        for (role, name) in [
            (Role::Dictate, dictate),
            (Role::Talk, talk),
            (Role::Card, card),
        ] {
            let combo = match parse_combo(name) {
                Ok(None) => continue,
                Ok(Some(c)) => c,
                Err(e) => {
                    refused.insert(role, Refused::new(Code::Unsupported, e));
                    continue;
                }
            };
            if let Some(other) = roles.role_of(&combo) {
                let why = format!("the same key as {}", other.as_str());
                refused.insert(role, Refused::new(Code::SameKey, why));
            } else if !classes.contains_key(Class::of(&combo).as_str()) {
                let key = hold::label(&combo);
                let why = match self.desktop {
                    Desktop::Wayfire(_) => format!("{key} {}", wayfire::NEEDS_011),
                    _ => format!("{key} cannot be used on {desktop}"),
                };
                refused.insert(role, Refused::new(Code::Unsupported, why));
            } else {
                roles.0.insert(role, combo);
            }
        }
        let mut report = self.backend.set_keys(&roles);
        report.refused.extend(refused);
        let out = self.use_keys(roles, report);
        if self.paused.take().is_some() {
            self.swallow_again();
        }
        self.report_caps();
        out
    }

    /// Hold exactly what was bound, and say what was not.
    fn use_keys(&mut self, mut roles: Roles, report: KeyReport) -> Value {
        // What was waiting to be told is older than this.
        drop(self.backend.bound_again());
        self.asked = roles.clone();
        roles.0.retain(|r, _| report.bound.contains(r));
        let classes = self.backend.caps().hold_keys.classes;
        let mut detail = serde_json::Map::new();
        for (role, combo) in &roles.0 {
            if let Some(cost) = classes.get(Class::of(combo).as_str()) {
                detail.insert(role.as_str().into(), json!({ "cost": cost }));
            }
        }
        let todo = self.machine.set_roles(roles);
        self.apply(todo);
        for n in &report.notes {
            self.problem(n.clone());
        }
        let bound: Vec<&str> = report.bound.iter().map(|r| r.as_str()).collect();
        self.off = report.refused.keys().copied().collect();
        let mut refused = serde_json::Map::new();
        for (role, r) in report.refused {
            if let Some(code) = r.code {
                let mut d = json!({ "code": code.as_str() });
                if let Some(owner) = r.owner {
                    d["owner"] = owner.into();
                }
                detail.insert(role.as_str().into(), d);
            }
            refused.insert(role.as_str().into(), r.why.into());
        }
        self.keys = json!({"bound": bound, "refused": refused, "detail": detail});
        self.keys.clone()
    }

    /// `pause-keys`: while a new key is recorded the app has to see every key,
    /// and none may start a dictation.
    fn pause_keys(&mut self, on: bool) -> Result<Value> {
        if !on {
            self.resume_keys();
        } else if self.round.is_some() {
            self.paused = Some(Instant::now() + PAUSE_AGE);
            let todo = self.machine.set_roles(Roles::default());
            self.apply(todo);
            self.backend.set_keys(&Roles::default());
            // What fails here is done again by the backend's `tick`.
            self.backend.swallow(&[])?;
        }
        Ok(proto::empty())
    }

    /// The end of [`Self::pause_keys`]: everything as it was asked for.
    fn resume_keys(&mut self) {
        if self.paused.take().is_none() {
            return;
        }
        let before = std::mem::take(&mut self.off);
        let roles = self.asked.clone();
        let mut report = self.backend.set_keys(&roles);
        // Only what is new.
        let mut news = report.clone();
        news.refused.retain(|r, _| !before.contains(r));
        for p in news.problems() {
            self.problem(p);
        }
        self.off = before;
        self.add_never_asked(&mut report);
        self.use_keys(roles, report);
        self.swallow_again();
        self.report_caps();
    }

    /// The refused roles that never got as far as the backend.
    fn add_never_asked(&self, report: &mut KeyReport) {
        for role in &self.off {
            if !self.asked.0.contains_key(role) {
                let old = |k: &str| self.keys[k][role.as_str()].clone();
                let why = old("refused").as_str().unwrap_or_default().to_owned();
                let mut r = Refused::from(why);
                r.code = [Code::Unsupported, Code::SameKey]
                    .into_iter()
                    .find(|c| old("detail")["code"] == c.as_str());
                report.refused.insert(*role, r);
            }
        }
    }

    /// Take the keys of the card again.
    fn swallow_again(&mut self) {
        let keys: Vec<SwallowKey> = self.swallowing.iter().copied().collect();
        if let Err(e) = self.backend.swallow(&keys) {
            self.problem(format!("{e:#}"));
        }
    }

    /// What changed without a request: the user took a hold key for something else
    /// or gave it back.
    fn report_news(&mut self) {
        let report = self.backend.bound_again();
        let Some(mut report) = report.filter(|_| self.paused.is_none()) else {
            return self.report_caps();
        };
        // [`Backend::refresh`] and [`Backend::tick`] have told them.
        report.notes.clear();
        let before = self.keys.clone();
        self.add_never_asked(&mut report);
        self.use_keys(self.asked.clone(), report);
        if self.keys == before {
            return self.report_caps();
        }
        self.caps = self.caps_now();
        self.out.event(&Event::Caps {
            caps: self.caps.clone(),
            keys: Some(self.keys.clone()),
        });
    }

    fn caps_now(&self) -> Caps {
        Caps {
            clipboard: self.caps.clipboard,
            field: self.caps.field,
            ..self.backend.caps()
        }
    }

    /// The backend's part of the caps can change on its own: a reload, or keys
    /// that turn out not to be there.
    fn report_caps(&mut self) {
        let now = self.caps_now();
        if now != self.caps {
            self.caps = now.clone();
            self.out.event(&Event::Caps {
                caps: now,
                keys: None,
            });
        }
    }

    fn recheck(&mut self) -> Value {
        // While the keys are free for a recording they stay so.
        let keys = if self.paused.is_some() {
            self.keys.clone()
        } else {
            let report = self.backend.recheck();
            self.use_keys(self.asked.clone(), report)
        };
        let now = self.backend.caps();
        self.caps = Caps {
            clipboard: self.caps.clipboard,
            field: if self.round.is_some() {
                self.caps.field || probe::field_available()
            } else {
                probe::field_expected()
            },
            ..now
        };
        json!({"caps": self.caps, "keys": keys})
    }

    /// No step here can be done for the user (see [`proto::Setup`]).
    fn setup_run(&mut self, step: &str) -> Value {
        let mut out = self.recheck();
        out["done"] = false.into();
        out["message"] = proto::setup_refusal(&self.caps.setup, step).into();
        out
    }

    fn swallow(&mut self, names: &[String]) -> Result<Value> {
        let mut keys: Vec<SwallowKey> = Vec::new();
        for n in names {
            match SwallowKey::parse(n) {
                Some(k) => keys.extend(k),
                None => bail!("unknown key {n:?}"),
            }
        }
        self.swallowing = keys.iter().copied().collect();
        self.swallow_asked = Instant::now();
        if self.paused.is_some() {
            return Ok(proto::empty());
        }
        let notes = self.backend.swallow(&keys)?;
        // Re-sent every 10 s: say it once.
        if notes != self.swallow_notes {
            for n in &notes {
                self.problem(n.clone());
            }
            self.swallow_notes = notes;
        }
        Ok(proto::empty())
    }

    /// `activate`: everything that changes something starts here.
    fn activate(&mut self) -> Result<Value> {
        if self.round.is_some() {
            return Ok(self.recheck());
        }
        self.rounds += 1;
        self.guard = guard::Guard::start(&self.args)
            .inspect_err(|e| log(format!("{e:#}")))
            .ok();
        let process = self.guard.as_ref().map(|g| g.process);
        self.backend =
            match self
                .desktop
                .start(&self.hud, self.own_pid, process, &self.tx, self.rounds)
            {
                Ok(b) => b,
                Err(e) => {
                    self.release_guard();
                    return Err(e);
                }
            };
        self.round = Some(self.rounds);
        self.shared_round.store(self.rounds, Ordering::SeqCst);
        self.lease_left = false;
        // Sweeps a lease that a killed process left, before ours is taken.
        self.caps.field = probe::field_available();
        let holds = lease::Holds::default();
        *self.holds.lock().unwrap_or_else(|p| p.into_inner()) = holds.clone();
        self.lease = self.args.ax_lease.then(|| lease::Lease::take(holds));
        let clipboard =
            crate::ax::with_deadline(Duration::from_millis(1500), || Some(Clipboard::start()))
                .unwrap_or_else(|| Err(anyhow!("the compositor does not answer")))
                .inspect_err(|e| log(format!("no clipboard: {e:#}")))
                .ok();
        self.caps.clipboard = clipboard.is_some();
        *self.clipboard.lock().unwrap_or_else(|p| p.into_inner()) = clipboard.map(Arc::new);
        self.active = None;
        self.locked = None;
        self.update_active();
        self.check_lock();
        Ok(self.recheck())
    }

    /// `deactivate`, and the end: give everything back.
    fn deactivate(&mut self) {
        if self.round.is_none() {
            return;
        }
        // Whatever the worker has not started yet is over.
        self.shared_round.store(0, Ordering::SeqCst);
        let todo = self.machine.set_roles(Roles::default());
        self.apply(todo);
        self.backend.shutdown();
        // Its events are of an old round from here on.
        self.round = None;
        self.backend = Box::new(Idle::new(self.desktop.clone(), self.caps.clone()));
        self.asked = Roles::default();
        self.paused = None;
        self.off.clear();
        self.placement = None;
        self.swallowing.clear();
        self.swallow_down.clear();
        self.swallow_notes.clear();
        if let Some((id, _)) = self.waiting_focus.take() {
            self.out.respond(&id, Err(anyhow!("not active any more")));
        }
        // The selection ends with its connection.
        *self.clipboard.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(lease) = self.lease.take() {
            self.lease_left = !lease.give_back();
        }
        if self.guard.is_none()
            && let Some(me) = records::Process::of(std::process::id())
        {
            clean_up_after(&self.desktop, me, None, &self.hud, 6);
        }
        self.release_guard();
    }

    /// The guard finishes what is left and ends.
    fn release_guard(&mut self) {
        if let Some(g) = self.guard.take() {
            g.release();
        }
    }

    /// Give the keys back when the app no longer asks for them.
    fn expire_swallow(&mut self) {
        if self.swallowing.is_empty() || self.swallow_asked.elapsed() < SWALLOW_AGE {
            return;
        }
        self.swallowing.clear();
        // What fails here is done again by the backend's `tick`.
        let left = self.backend.swallow(&[]).err();
        self.problem(format!(
            "Claude did not ask for the card's keys for {} s: apps get them again{}",
            SWALLOW_AGE.as_secs(),
            left.map_or_else(String::new, |e| format!(" ({e:#})"))
        ));
    }

    /// Without its guard a kill would leave keys taken.
    fn keep_guard(&mut self) {
        if self.guard.as_mut().is_some_and(guard::Guard::is_running) {
            return;
        }
        log("starting a new guard process");
        self.guard = None;
        let new =
            guard::Guard::start(&self.args).and_then(|g| match self.backend.set_guard(g.process) {
                Ok(()) => Ok(g),
                Err(e) => {
                    g.release();
                    Err(e)
                }
            });
        match new {
            Ok(g) => self.guard = Some(g),
            Err(e) => log(format!("the guard process: {e:#}")),
        }
    }

    fn focus_window(&mut self, id: u64) -> Result<Value> {
        // Asked for before every paste, mostly for the window that has the
        // focus anyway. Focusing it again would move the pointer to its middle
        // on Hyprland.
        if !matches!(self.windows.focused(), Ok(Some(w)) if w.id == id) {
            self.windows.focus(id)?;
        }
        self.update_active();
        self.close_hud();
        Ok(proto::empty())
    }

    /// The card lost the focus or is gone: it only takes clicks if it asked.
    fn close_hud(&mut self) {
        let open = self.placement.is_some_and(|p| p.clicks);
        if let Err(e) = self.backend.hud_open(open) {
            self.problem(format!("the card's focus rule: {e:#}"));
        }
    }

    /// The card may be asked for before its window exists: answered when it
    /// appears, or after [`HUD_WAIT`].
    fn focus_hud(&mut self, id: Value) {
        match self.hud_window() {
            Ok(Some(w)) => {
                let r = self
                    .backend
                    .hud_open(true)
                    .and_then(|()| self.windows.focus(w.id));
                self.update_active();
                self.out.respond(&id, r.map(|()| proto::empty()));
            }
            Ok(None) => {
                let until = Instant::now() + HUD_WAIT;
                if let Some((old, _)) = self.waiting_focus.replace((id, until)) {
                    self.out
                        .respond(&old, Err(anyhow!("replaced by a newer request")));
                }
            }
            Err(e) => self.out.respond(&id, Err(e)),
        }
    }

    fn settle_focus(&mut self) {
        let Some((id, until)) = self.waiting_focus.take() else {
            return;
        };
        match self.hud_window() {
            Ok(None) if Instant::now() < until => self.waiting_focus = Some((id, until)),
            Ok(None) => self
                .out
                .respond(&id, Err(anyhow!("the card has no window"))),
            _ => self.focus_hud(id),
        }
    }

    fn hud(
        &mut self,
        action: HudAction,
        owner: Option<u64>,
        rect: Option<WireRect>,
        clicks: bool,
    ) -> Result<Value> {
        match action {
            HudAction::Prepare => self.backend.hud_prepare()?,
            HudAction::Show => {
                self.placement = Some(Placement {
                    owner,
                    rect,
                    clicks,
                });
                // Not while it has the focus: that would take it away.
                if !matches!(self.active, Some((_, true))) {
                    self.close_hud();
                }
                if let Some(id) = owner {
                    self.target.store(id, Ordering::SeqCst);
                }
                // Usually the window appears after this; `Mapped` places it.
                self.place_hud()?;
            }
            HudAction::Hide => {
                self.placement = None;
                self.close_hud();
            }
        }
        Ok(proto::empty())
    }

    /// `false`: `quit`.
    fn request(&mut self, line: &str, at: Instant) -> bool {
        let (id, req) = match proto::parse_request(line) {
            Ok(r) => r,
            Err((id, e)) => {
                if id.is_null() {
                    self.problem(e);
                } else {
                    self.out.respond(&id, Err(anyhow!(e)));
                }
                return true;
            }
        };
        let looks = matches!(
            req,
            Request::Quit
                | Request::Activate
                | Request::Deactivate
                | Request::Recheck
                | Request::Probe
                | Request::PauseKeys { .. }
        );
        if self.round.is_none() && !looks {
            self.out
                .respond(&id, Err(anyhow!("not active: send activate first")));
            return true;
        }
        let result = match req {
            Request::Quit => {
                self.out.respond(&id, Ok(proto::empty()));
                return false;
            }
            Request::Activate => self.activate(),
            Request::Deactivate => {
                self.deactivate();
                Ok(proto::empty())
            }
            Request::SetKeys {
                talk,
                card,
                dictate,
            } => Ok(self.set_keys(&talk, &card, &dictate)),
            Request::PauseKeys { on } => self.pause_keys(on),
            Request::Recheck => Ok(self.recheck()),
            Request::SetupRun { id, step } => {
                Ok(self.setup_run(step.as_deref().or(id.as_str()).unwrap_or_default()))
            }
            Request::Swallow { keys } => self.swallow(&keys),
            Request::SwallowOff => self.swallow(&[]),
            Request::Focus {
                target: Some(FocusTarget::Hud),
                ..
            } => {
                self.focus_hud(id);
                return true;
            }
            Request::Focus { hwnd: Some(w), .. } => self.focus_window(w),
            Request::Focus { .. } => Err(anyhow!("neither hwnd nor target")),
            Request::Hud {
                action,
                owner,
                rect,
                clicks,
            } => self.hud(action, owner, rect, clicks),
            slow => {
                if let Err(e) = self.worker.send((id, slow, at, self.round.unwrap_or(0))) {
                    self.out.respond(&e.0.0, Err(anyhow!("internal error")));
                }
                return true;
            }
        };
        self.out.respond(&id, result);
        true
    }

    fn busy(&self) -> bool {
        !self.swallowing.is_empty() || self.machine.is_active() || self.placement.is_some()
    }

    fn run(&mut self, rx: &Receiver<Msg>) -> Exit {
        let mut next_tick = Instant::now() + IDLE_TICK;
        let mut requests: VecDeque<(String, Instant)> = VecDeque::new();
        loop {
            let until = [
                self.machine.deadline(),
                self.waiting_focus.as_ref().map(|(_, t)| *t),
                self.paused,
            ]
            .into_iter()
            .flatten()
            .fold(next_tick, Instant::min);
            let wait = if requests.is_empty() {
                until.saturating_duration_since(Instant::now())
            } else {
                Duration::ZERO
            };
            // Everything that arrived, key events first: while a request was
            // slow a key may have gone down and up, and time only counts
            // after both. The focus is read once, after them.
            let mut focus = false;
            let mut next = match rx.recv_timeout(wait) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Exit::Asked,
            };
            while let Some(msg) = next {
                match msg {
                    Msg::Line(l, at) => requests.push_back((l, at)),
                    Msg::Raw(_, _, round) if self.round != Some(round) => {}
                    Msg::Raw(Raw::Focus, ..) => focus = true,
                    Msg::Raw(raw, at, _) => {
                        if let Some(exit) = self.raw(raw, at) {
                            return exit;
                        }
                    }
                    // A closed stdout: the app is gone.
                    Msg::Eof | Msg::Signal | Msg::StdoutClosed => return Exit::Asked,
                    Msg::Panicked => return Exit::Failed("internal error".into()),
                }
                next = rx.try_recv().ok();
            }
            if STDERR_CLOSED.load(Ordering::SeqCst) {
                return Exit::Asked;
            }
            let now = Instant::now();
            let todo = self.machine.tick(now);
            self.apply(todo);
            if focus {
                self.update_active();
            }
            if self.waiting_focus.as_ref().is_some_and(|(_, t)| now >= *t) {
                self.settle_focus();
            }
            if self.paused.is_some_and(|t| now >= t) {
                log("the recording of a key was never ended");
                self.resume_keys();
            }
            if now >= next_tick && self.round.is_none() {
                next_tick = now + IDLE_TICK;
                if start_time(self.own_pid) != self.own_start {
                    return Exit::Asked;
                }
                if self.lease_left {
                    self.lease_left = !lease::restore();
                }
            }
            if now >= next_tick {
                if start_time(self.own_pid) != self.own_start {
                    return Exit::Asked;
                }
                self.keep_guard();
                self.expire_swallow();
                for p in self.backend.tick() {
                    self.problem(p);
                }
                self.report_news();
                // Some focus changes come without an event (a launcher or a
                // lock screen takes the keyboard).
                if self.busy() {
                    self.update_active();
                }
                if self.busy() || self.lock_read.elapsed() >= LOCK_POLL {
                    self.check_lock();
                }
                next_tick = now + IDLE_TICK;
            }
            if self.busy() {
                next_tick = next_tick.min(now + BUSY_TICK);
            }
            // One request, then the key events again.
            if let Some((line, at)) = requests.pop_front()
                && !self.request(&line, at)
            {
                return Exit::Asked;
            }
        }
    }

    fn shutdown(&mut self) {
        self.deactivate();
        if self.lease_left {
            lease::restore();
        }
    }
}

/// Hold keys where binds go by key code and can be shared with applications
/// (sway, Hyprland).
const BY_CODE: [(&str, &str); 5] = [
    ("right-modifier", "shared"),
    ("left-modifier", "shared"),
    ("modifier-pair", "shared"),
    ("function", "taken"),
    ("function-high", "taken"),
];

/// A watch installed later than this after the key press may have missed
/// another key. It takes 5 ms; a machine under load needs more. Nobody types
/// Right Ctrl + C and then stays on Right Ctrl until a hold starts (250 ms at
/// the earliest), so what this lets through is a key in the first moment of a
/// real hold.
const WATCH_LATE: Duration = Duration::from_millis(150);

fn check_watch_time(pressed: Instant) -> Result<()> {
    let took = pressed.elapsed();
    if took > crate::ax::patient(WATCH_LATE) {
        bail!("the computer was too busy ({} ms)", took.as_millis());
    }
    Ok(())
}

// ------------------------------------------------------------------- start

/// The compositor to serve, with what its cleanup needs.
#[derive(Clone)]
enum Desktop {
    Sway(std::path::PathBuf),
    Hyprland(crate::abort::hypr::Paths),
    Niri(std::path::PathBuf),
    Umbriel(std::path::PathBuf),
    Wayfire(wayfire::Paths),
}

/// Which compositor this is. A program started from another session's terminal
/// has that session's variables too, so more than one marker can be set:
///
/// 1. a socket that answers and whose name has this very `WAYLAND_DISPLAY` in it
///    (Umbriel, niri, Wayfire): it cannot be an inherited one, nor one that an
///    earlier session left in the environment;
/// 2. sway, when it answers, then Hyprland (the order of `abort-watch`);
/// 3. any other sign of niri, then of Wayfire.
fn detect() -> Result<Desktop, String> {
    if let Some(sock) = umbriel::socket() {
        return Ok(Desktop::Umbriel(sock));
    }
    if let Some(sock) = niri::socket_here() {
        return Ok(Desktop::Niri(sock));
    }
    if let Some(paths) = wayfire::Paths::here() {
        return Ok(Desktop::Wayfire(paths));
    }
    match crate::abort::detect() {
        Session::Sway(sock) => Ok(Desktop::Sway(sock)),
        Session::Hyprland(paths) => Ok(Desktop::Hyprland(paths)),
        Session::Other(why) => niri::socket()
            .map(Desktop::Niri)
            .or_else(|| wayfire::Paths::any().map(Desktop::Wayfire))
            .ok_or(why),
    }
}

/// Why a desktop cannot be served, and what the user can do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    reason: String,
    setup: Vec<Setup>,
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        let setup = Vec::new();
        Self { reason, setup }
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        format!("{e:#}").into()
    }
}

impl Desktop {
    fn name(&self) -> &'static str {
        match self {
            Desktop::Sway(_) => "sway",
            Desktop::Hyprland(_) => "hyprland",
            Desktop::Niri(_) => "niri",
            Desktop::Umbriel(_) => "umbriel",
            Desktop::Wayfire(_) => "wayfire",
        }
    }

    /// What users call it.
    fn title(&self) -> &'static str {
        match self {
            Desktop::Sway(_) => "sway",
            Desktop::Hyprland(_) => "Hyprland",
            Desktop::Niri(_) => "niri",
            Desktop::Umbriel(_) => "Umbriel",
            Desktop::Wayfire(_) => "Wayfire",
        }
    }

    /// What could be served here, without changing anything. `clipboard` and
    /// `field` are for the caller.
    fn look(&self) -> Result<Caps, Refusal> {
        let (notes, setup) = match self {
            Desktop::Sway(sock) => {
                sway::look(sock)?;
                sway::hints(sock)
            }
            Desktop::Hyprland(p) => (hypr::notes(hypr::check(&p.sock)?), Vec::new()),
            Desktop::Niri(sock) => return Ok(niri::caps(niri::look(sock)?, None)),
            Desktop::Umbriel(sock) => {
                umbriel::look(sock)?;
                return Ok(umbriel::caps());
            }
            Desktop::Wayfire(p) => {
                wayfire::look_at(p)?;
                return Ok(wayfire::caps(wayfire::reports_releases(&p.sock)));
            }
        };
        Ok(Caps {
            keys: "modifier",
            stray: true,
            swallow: true,
            clipboard: false,
            hud: "managed",
            hud_over_fullscreen: matches!(self, Desktop::Hyprland(_)),
            window: true,
            field: false,
            hold_keys: HoldKeys::new(&BY_CODE),
            notes,
            setup,
        })
    }

    /// A killed process left something in the compositor and nobody has cleaned
    /// up yet.
    fn is_stale(&self) -> bool {
        match self {
            Desktop::Sway(sock) => sway::record_dir(sock).is_ok_and(|d| sway::has_dead(&d)),
            Desktop::Hyprland(p) => hypr::record_dir(p).is_ok_and(|d| hypr::has_dead(&d)),
            Desktop::Niri(_) => niri::record_dir().is_ok_and(|d| niri::has_dead(&d)),
            Desktop::Umbriel(sock) => {
                umbriel::record_dir(sock).is_ok_and(|d| umbriel::has_dead(&d))
            }
            // Its binds end with the connection.
            Desktop::Wayfire(_) => false,
        }
    }

    fn windows(&self) -> Result<Arc<dyn Windows>> {
        Ok(match self {
            Desktop::Sway(sock) => sway::windows(sock),
            Desktop::Hyprland(p) => hypr::windows(&p.sock, hypr::is_conf(&p.sock)?),
            Desktop::Niri(sock) => niri::windows(sock),
            Desktop::Umbriel(sock) => umbriel::windows(sock),
            Desktop::Wayfire(p) => wayfire::windows(&p.sock),
        })
    }

    fn start(
        &self,
        hud: &HudMatch,
        own_pid: u32,
        guard: Option<records::Process>,
        tx: &Sender<Msg>,
        round: u32,
    ) -> Result<Box<dyn Backend>> {
        let tx = tx.clone();
        let sink = Box::new(move |raw, at| drop(tx.send(Msg::Raw(raw, at, round))));
        Ok(match self.clone() {
            Desktop::Sway(sock) => Box::new(sway::Sway::start(sock, hud.clone(), guard, sink)?),
            Desktop::Hyprland(paths) => {
                Box::new(hypr::Hyprland::start(paths, hud.clone(), guard, sink)?)
            }
            Desktop::Niri(sock) => Box::new(niri::Niri::start(sock, hud.clone(), guard, sink)?),
            Desktop::Umbriel(sock) => {
                Box::new(umbriel::Umbriel::start(sock, hud.clone(), guard, sink)?)
            }
            Desktop::Wayfire(p) => {
                Box::new(wayfire::Wayfire::start(&p, hud.clone(), own_pid, sink)?)
            }
        })
    }

    /// What is left to do once process `me` has ended (in its guard).
    /// `guard`: the one that asks.
    fn finish(
        &self,
        me: records::Process,
        guard: Option<records::Process>,
        hud: &HudMatch,
    ) -> Result<()> {
        match self {
            Desktop::Sway(sock) => sway::finish(sock, &sway::record_dir(sock)?, me, guard),
            Desktop::Hyprland(p) => hypr::finish(&p.sock, &hypr::record_dir(p)?, me, guard, hud),
            Desktop::Niri(sock) => niri::finish(sock, &niri::record_dir()?, me, guard),
            Desktop::Umbriel(sock) => umbriel::finish(sock, &umbriel::record_dir(sock)?, me, guard),
            // Its binds ended with the connection of `me`.
            Desktop::Wayfire(_) => Ok(()),
        }
    }

    fn is_gone(&self) -> bool {
        let sock = match self {
            Desktop::Sway(sock) | Desktop::Niri(sock) | Desktop::Umbriel(sock) => sock,
            Desktop::Hyprland(p) => &p.sock,
            Desktop::Wayfire(p) => &p.sock,
        };
        crate::ax::connect(sock).is_err_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        })
    }
}

/// The guard's work: finish the cleanup of `me`, however long the compositor
/// takes to answer again.
fn clean_up_after(
    desktop: &Desktop,
    me: records::Process,
    guard: Option<records::Process>,
    hud: &HudMatch,
    tries: usize,
) {
    for n in 0..tries {
        if desktop.finish(me, guard, hud).is_ok() || desktop.is_gone() {
            break;
        }
        // A compositor that hangs for minutes still has our keys.
        std::thread::sleep(Duration::from_millis(if n < 30 { 500 } else { 5000 }));
    }
}

/// The backend before `activate`: it changes nothing.
struct Idle {
    desktop: Desktop,
    caps: Caps,
}

impl Idle {
    fn new(desktop: Desktop, caps: Caps) -> Self {
        Self { desktop, caps }
    }
}

impl Backend for Idle {
    fn caps(&self) -> Caps {
        self.caps.clone()
    }

    fn set_keys(&mut self, _: &Roles) -> KeyReport {
        KeyReport::default()
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        None
    }

    fn recheck(&mut self) -> KeyReport {
        match self.desktop.look() {
            Ok(caps) => self.caps = caps,
            Err(e) => {
                log(format!("looking again: {}", e.reason));
                if !e.setup.is_empty() {
                    self.caps.setup = e.setup;
                }
            }
        }
        KeyReport::default()
    }

    fn watch(&mut self, _: &hold::Combo, _: Instant) -> Result<()> {
        bail!("not active")
    }

    fn unwatch(&mut self) {}

    fn swallow(&mut self, _: &[SwallowKey]) -> Result<Vec<String>> {
        bail!("not active")
    }

    fn hud_prepare(&mut self) -> Result<()> {
        bail!("not active")
    }

    fn hud_place(&mut self, _: u64, _: i32, _: i32) -> Result<()> {
        bail!("not active")
    }

    fn locked(&self) -> Option<bool> {
        None
    }

    fn refresh(&mut self, _: Refresh) -> Vec<String> {
        Vec::new()
    }

    fn set_guard(&mut self, _: records::Process) -> Result<()> {
        Ok(())
    }

    fn shutdown(&mut self) {}
}

/// `--guard-of`: wait for the end of that process, then clean up after it.
fn be_guard(of: records::Process, args: &QuickWriteArgs) -> ExitCode {
    guard::detach();
    let hud = HudMatch {
        app_id: args.app_id.clone(),
        title: args.hud_title.clone(),
    };
    // Now, while the compositor is there to be found.
    let find = || {
        (0..5).find_map(|_| {
            detect()
                .inspect_err(|_| std::thread::sleep(Duration::from_millis(300)))
                .ok()
        })
    };
    let desktop = find();
    guard::wait_for_end();
    let me = records::Process::of(std::process::id());
    if let Some(desktop) = desktop.or_else(find) {
        clean_up_after(&desktop, of, me, &hud, usize::MAX);
    }
    // After `deactivate` the process gave it back itself, and may have a new one.
    if args.ax_lease && !of.is_running() {
        let _ = cu_atspi::blocking::restore(of.pid);
    }
    ExitCode::SUCCESS
}

/// What ends the process while it is starting: the app is gone, or the start
/// takes too long. The guard cleans up.
struct Starting(Arc<AtomicBool>);

impl Starting {
    fn watch(own_pid: u32, own_start: Option<u64>, eof: Arc<AtomicBool>) -> Result<Self> {
        let on = Arc::new(AtomicBool::new(true));
        let still = on.clone();
        let begun = Instant::now();
        std::thread::Builder::new()
            .name("start".into())
            .spawn(move || {
                while still.load(Ordering::SeqCst) {
                    let gone = eof.load(Ordering::SeqCst) || start_time(own_pid) != own_start;
                    let late = begun.elapsed() > crate::ax::patient(START_LIMIT);
                    if (gone || late) && still.swap(false, Ordering::SeqCst) {
                        if late {
                            let reason = "the desktop does not answer".to_owned();
                            let setup = Vec::new();
                            say(&Event::Unavailable { reason, setup });
                        }
                        // SAFETY: ends the process at once; other threads may
                        // hang in system calls.
                        unsafe { libc::_exit(0) };
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            })?;
        Ok(Self(on))
    }

    /// `false`: the end has begun.
    fn done(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

fn read_stdin(tx: &Sender<Msg>, eof: &AtomicBool) {
    let mut input = BufReader::new(std::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(1..)) {
            eof.store(true, Ordering::SeqCst);
            let _ = tx.send(Msg::Eof);
            return;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if !text.is_empty() && tx.send(Msg::Line(text.to_owned(), Instant::now())).is_err() {
            return;
        }
    }
}

fn install_panic_hook(tx: Sender<Msg>) {
    let tx = Mutex::new(tx);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev(info);
        // Also from another thread: a half-working process must clean up.
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(Msg::Panicked);
        }
    }));
}

fn serve(args: &QuickWriteArgs) -> Result<ExitCode> {
    let own_start = start_time(args.own_pid);
    if own_start.is_none() {
        bail!("process {} is not running", args.own_pid);
    }
    let hud = HudMatch {
        app_id: args.app_id.clone(),
        title: args.hud_title.clone(),
    };
    let (tx, rx) = mpsc::channel::<Msg>();
    // First: every later thread inherits the signal mask.
    watch_signals(tx.clone())?;
    let eof = Arc::new(AtomicBool::new(false));
    let starting = Starting::watch(args.own_pid, own_start, eof.clone())?;
    let lines = tx.clone();
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || read_stdin(&lines, &eof))
        .context("cannot read stdin")?;
    let unavailable = |why: Refusal| {
        if starting.done() {
            let Refusal { reason, setup } = why;
            say(&Event::Unavailable { reason, setup });
        }
        Ok(ExitCode::SUCCESS)
    };
    let desktop = match detect() {
        Ok(d) => d,
        Err(why) => {
            let reason = format!("Quick write is not available here: {why}");
            return unavailable(reason.into());
        }
    };
    let closed = tx.clone();
    let out = Out::start(move || drop(closed.send(Msg::StdoutClosed)))?;
    install_panic_hook(tx.clone());
    let field = std::thread::spawn(probe::field_expected);
    let found = desktop.look().and_then(|c| Ok((c, desktop.windows()?)));
    let (mut caps, windows) = match found {
        Ok(r) => r,
        Err(why) => return unavailable(why),
    };
    caps.clipboard = crate::ax::with_deadline(Duration::from_millis(1500), || Conn::connect().ok())
        .is_some_and(|c| clipboard_available(&c.globals));
    caps.field = field.join().unwrap_or(false);
    let target = Arc::new(AtomicU64::new(0));
    let clipboard = SharedClipboard::default();
    let round = SharedRound::default();
    let keymaps = Arc::new(Keymaps::default());
    let holds = SharedHolds::default();
    let worker = Worker {
        windows: windows.clone(),
        clipboard: clipboard.clone(),
        own_pid: args.own_pid,
        hud: hud.clone(),
        target: target.clone(),
        round: round.clone(),
        keymaps: keymaps.clone(),
        holds: holds.clone(),
    };
    if !starting.done() {
        // The process is ending.
        std::thread::sleep(Duration::from_secs(5));
    }
    out.event(&Event::Ready {
        desktop: desktop.name(),
        caps: caps.clone(),
    });
    // sway cannot tell the release that follows another key.
    let after_stray = !matches!(desktop, Desktop::Sway(_));
    let mut app = App {
        backend: Box::new(Idle::new(desktop.clone(), caps.clone())),
        desktop,
        round: None,
        rounds: 0,
        clipboard,
        lease: None,
        holds,
        lease_left: false,
        shared_round: round,
        keymaps,
        tx,
        windows,
        machine: HoldMachine::new(after_stray),
        asked: Roles::default(),
        keys: json!({"bound": [], "refused": {}, "detail": {}}),
        off: BTreeSet::new(),
        paused: None,
        worker: start_worker(worker, out.clone())?,
        out: out.clone(),
        own_pid: args.own_pid,
        own_start,
        hud,
        active: None,
        target,
        placement: None,
        waiting_focus: None,
        swallowing: BTreeSet::new(),
        swallow_asked: Instant::now(),
        swallow_down: BTreeMap::new(),
        spoiled: None,
        caps,
        swallow_notes: Vec::new(),
        locked: None,
        lock_read: Instant::now(),
        args: args.clone(),
        guard: None,
    };
    let exit = catch_unwind(AssertUnwindSafe(|| app.run(&rx)))
        .unwrap_or_else(|_| Exit::Failed("internal error".into()));
    if let Exit::Failed(msg) = &exit {
        app.problem(msg.clone());
    }
    if catch_unwind(AssertUnwindSafe(|| app.shutdown())).is_err() {
        log("the cleanup failed; the next start finishes it");
    }
    out.flush();
    // The clipboard selection ends with this process's connection.
    Ok(match exit {
        Exit::Asked => ExitCode::SUCCESS,
        Exit::Failed(_) => ExitCode::FAILURE,
    })
}

pub fn run(args: &QuickWriteArgs) -> ExitCode {
    if let Some(of) = args.guard_of {
        return be_guard(of, args);
    }
    serve(args).unwrap_or_else(|e| {
        log(format!("{e:#}"));
        ExitCode::FAILURE
    })
}

// ------------------------------------------------------------------ doctor

/// `doctor.quickWrite`: what `quick-write` could do here. Changes nothing.
pub fn doctor(clipboard: bool) -> Value {
    let (name, looked, stale) = match detect() {
        Err(why) => ("other", Err(why.into()), false),
        Ok(desktop) => {
            let (name, stale) = (desktop.name(), desktop.is_stale());
            let looked =
                crate::ax::with_deadline(Duration::from_millis(1500), move || Some(desktop.look()))
                    .unwrap_or_else(|| {
                        Err(Refusal::from(
                            "the compositor did not answer in time".to_owned(),
                        ))
                    });
            (name, looked, stale)
        }
    };
    // What the user can do is told in both cases.
    let (caps, reason, setup) = match looked {
        Ok(caps) => {
            let setup = caps.setup.clone();
            (Some(caps), None, setup)
        }
        Err(why) => (None, Some(why.reason), why.setup),
    };
    let has = |f: fn(&Caps) -> bool| caps.as_ref().is_some_and(f);
    let mut out = json!({
        "available": caps.is_some(),
        "desktop": name,
        "reason": reason,
        "keys": caps.as_ref().map_or("none", |c| c.keys),
        "stray": has(|c| c.stray),
        "swallow": has(|c| c.swallow),
        "clipboard": caps.is_some() && clipboard,
        "hud": caps.as_ref().map_or("none", |c| c.hud),
        "hudOverFullscreen": has(|c| c.hud_over_fullscreen),
        "stale": stale,
        "notes": caps.map(|c| c.notes).unwrap_or_default(),
        "setup": setup,
    });
    if name == "hyprland" && hypr::test_unscoped() {
        out["testUnscoped"] = true.into();
    }
    out
}

/// Can the clipboard half work with these globals?
pub fn clipboard_available(g: &Globals) -> bool {
    clipboard::available(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_remembered_until_a_reload() {
        let k = Keymaps::default();
        let virt = || Err(anyhow!("a virtual keyboard's"));
        assert!(k.get(virt).is_err(), "never a guess");
        assert!(!k.is_known());
        assert!(k.get(|| Ok(Layouts::default())).is_ok());
        assert!(k.is_known());
        assert!(k.get(virt).is_ok());
        k.reloaded();
        assert!(!k.is_known());
        assert!(k.get(virt).is_err(), "perhaps another layout");
    }

    #[test]
    fn who_decides_about_a_paste() {
        let d = Decision::default();
        assert!(d.take(Decision::SENT));
        assert!(!d.take(Decision::DROPPED), "sent: never \"not pasted\"");
        let d = Decision::default();
        assert!(d.take(Decision::DROPPED));
        assert!(!d.take(Decision::SENT), "given up: no key any more");
    }

    /// One window after the other has the focus; what was asked for, in order.
    struct Desk {
        focus: Mutex<VecDeque<u64>>,
        locked: bool,
        asked: Mutex<Vec<&'static str>>,
    }

    impl Windows for Desk {
        fn focused(&self) -> Result<Option<Win>> {
            self.asked.lock().unwrap().push("window");
            let id = self.focus.lock().unwrap().pop_front();
            Ok(id.map(|id| Win {
                id,
                pid: Some(1),
                app_id: String::new(),
                instance: None,
                title: String::new(),
                rect: None,
                content: None,
                scale: 1.0,
                workarea: None,
            }))
        }

        fn list(&self) -> Result<Vec<Win>> {
            Ok(Vec::new())
        }

        fn focus(&self, _: u64) -> Result<()> {
            Ok(())
        }

        fn locked(&self) -> Option<bool> {
            self.asked.lock().unwrap().push("lock");
            Some(self.locked)
        }
    }

    #[test]
    fn the_last_look_before_a_paste() {
        let look = |focus: &[u64], locked, password| {
            let d = Desk {
                focus: Mutex::new(focus.iter().copied().collect()),
                locked,
                asked: Mutex::default(),
            };
            let why = wrong_target(&d, 7, |w| {
                assert_eq!(w.id, 7, "the field of the target");
                d.asked.lock().unwrap().push("field");
                password
            });
            (why, d.asked.into_inner().unwrap())
        };
        let (why, asked) = look(&[7, 7], false, false);
        assert_eq!(why, None, "also when the field did not answer");
        assert_eq!(asked, ["window", "field", "lock", "window"]);
        // The user went on to the password in the same window.
        assert_eq!(look(&[7, 7], false, true).0, Some(PASSWORD));
        assert_eq!(look(&[7, 7], true, false).0, Some("the screen is locked"));
        assert_eq!(look(&[8], false, false).0, Some(OTHER_WINDOW));
        // While the application answered.
        assert_eq!(look(&[7, 8], false, false).0, Some(OTHER_WINDOW));
        assert_eq!(look(&[7], false, false).0, Some(OTHER_WINDOW), "no window");
    }

    fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn hud_goes_bottom_centre_of_the_usable_area() {
        let hud = r(0, 0, 508, 590);
        // A second output, a 30 px bar at the top.
        let area = r(1600, 30, 1280, 690);
        assert_eq!(
            hud_position(hud, Some(area), 1.0, None),
            (1600 + 386, 30 + 100)
        );
        // An explicit place, in physical px.
        let want = WireRect {
            x: 300.0,
            y: 150.0,
            width: 762.0,
            height: 885.0,
        };
        assert_eq!(hud_position(hud, Some(area), 1.5, Some(want)), (200, 100));
        assert_eq!(hud_position(r(5, 6, 1, 1), None, 1.0, None), (5, 6));
    }

    #[test]
    fn unknown_arguments_are_dropped() {
        let split = |a: &[&str]| {
            let (keep, dropped) = known_args(a.iter().map(OsString::from));
            let text = |v: Vec<OsString>| -> Vec<String> {
                v.into_iter().map(|s| s.into_string().unwrap()).collect()
            };
            (text(keep), text(dropped))
        };
        let (keep, dropped) = split(&[
            "--own-pid",
            "7",
            "--x11-bridge",
            "/x/y",
            "--hud-title",
            "--odd",
            "--ax-lease",
            "--new-flag",
            "--app-id=a",
            "--other=1",
            "stray",
        ]);
        // A known option keeps its value, whatever that looks like.
        assert_eq!(
            keep,
            [
                "--own-pid",
                "7",
                "--hud-title",
                "--odd",
                "--ax-lease",
                "--app-id=a"
            ]
        );
        assert_eq!(
            dropped,
            ["--x11-bridge", "/x/y", "--new-flag", "--other=1", "stray"]
        );
    }

    #[test]
    fn start_times() {
        assert!(start_time(std::process::id()).is_some());
        assert_eq!(start_time(0), None);
    }
}
