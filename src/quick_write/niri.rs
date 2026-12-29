//! Quick write on niri. Every mechanism here was measured on niri's development
//! branch (c8c137d) or read in its source.
//!
//! **Which niri.** A binding can report press and release since the version after
//! 26.04. Development builds call themselves 26.04 as well: the
//! `xx_hotkey_manager_v1` global, added a little later, tells them apart.
//!
//! **Bindings.** niri has no request to add one. It reads them from its
//! configuration files and watches those, so ours are in a file of their own
//! ([`conf::FILE`]) that the user includes once. Writing it and asking for a
//! reload takes 5 to 35 ms, and niri says when it is done. A binding can only
//! start a program: this one, as `quick-write-signal`, which sends one datagram to
//! every running `quick-write` (3 to 5 ms after the key).
//!
//! **Hold keys.** `press` and `release` with `pass-through`, so applications get
//! the key. Once the press has run niri runs the release, whatever comes in
//! between: other keys, a reload without the binding, a locked session. The two
//! programs can overtake each other ([`Edges`]).
//!
//! **Other keys during a hold** are bound when a modifier hold key goes down,
//! also with `pass-through`, and only then: they start a program each and come
//! before shortcuts that other applications registered. niri revokes such an
//! `xx-hotkey-v1` shortcut for good when it reads a binding for the same keys.
//! So a hold of a function key or the like does not watch them, and those keys
//! are the defaults here ([`DEFAULTS`]). Mouse buttons cannot be passed through,
//! so they are not watched, and media keys are left out.
//!
//! **Which keyboard.** niri does not tell a virtual keyboard from a real one.
//!
//! **One file for all.** Every process writes what it has in a record
//! ([`super::records`]) and then the file from all records, with the lock held.
//! It is below `$XDG_RUNTIME_DIR` and so gone after a logout. Nobody but a killed
//! process whose guard was killed as well leaves bindings behind; the first key
//! that then reaches nobody cleans up ([`signal`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::backend::{Backend, HudMatch, KeyReport, Raw, RawSink, Refresh, Win, Windows};
use super::hold::{self, Combo, HoldKey, KeyEvent, Roles};
use super::key_names::{self, Names};
use super::lockers;
use super::niri_conf::{self as conf, Bind, UserConf};
use super::proto::{Caps, HoldKeys, Refused, Setup, SwallowKey};
use super::records::{self, Records};
use crate::conn::Conn;
use crate::output::Rect;

/// For one request.
const TIMEOUT: Duration = Duration::from_millis(1000);
/// A watch that comes later than this after the key press is too late: a hold
/// starts after 250 ms at the earliest. niri needs 10 to 80 ms, more when the
/// computer is busy.
const WATCH_LATE: Duration = Duration::from_millis(230);
/// For a reload nobody holds a key for. `set-keys` can need two of them, and the
/// app waits 2 s for its answer.
const LOAD_WAIT: Duration = Duration::from_millis(900);
/// How often records of killed processes are looked for.
const CLEAN_EVERY: Duration = Duration::from_secs(5);
/// The hold keys that count when the user chose none: dictate, talk, card.
const DEFAULTS: [&str; 3] = ["f8", "f9", "f7"];

// --------------------------------------------------------------------- IPC

/// The socket when it certainly belongs to the display this process is on:
/// niri calls it `niri.<display>.<pid>.sock`.
pub fn socket_here() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY").map(PathBuf::from)?;
    socket().filter(|s| is_socket_of(s, &display) && crate::ax::connect(s).is_ok())
}

fn is_socket_of(sock: &Path, display: &Path) -> bool {
    let name = |p: &Path| Some(p.file_name()?.to_str()?.to_owned());
    let pid = name(sock).zip(name(display)).and_then(|(sock, display)| {
        let rest = sock.strip_prefix("niri.")?.strip_prefix(&display)?;
        Some(rest.strip_prefix('.')?.strip_suffix(".sock")?.to_owned())
    });
    pid.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The socket the environment names. It may be inherited.
pub fn socket() -> Option<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn request(sock: &Path, req: &Value) -> Result<Value> {
    let mut s = crate::ax::connect(sock).context("connect NIRI_SOCKET")?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.write_all(format!("{req}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    let mut reply: Value = serde_json::from_str(&line).context("niri's answer")?;
    if let Some(e) = reply.get("Err") {
        bail!("niri: {}", e.as_str().unwrap_or("refused"));
    }
    Ok(reply["Ok"].take())
}

/// A request that is answered under its own name.
fn ask(sock: &Path, what: &str) -> Result<Value> {
    let mut v = request(sock, &json!(what))?;
    match v.get_mut(what) {
        Some(v) => Ok(v.take()),
        None => bail!("niri sent something else for {what}"),
    }
}

fn act(sock: &Path, name: &str, args: Value) -> Result<()> {
    request(sock, &json!({ "Action": { name: args } })).map(drop)
}

/// `26.04 (c8c137d)` -> `(26, 4)`.
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split_whitespace().next()?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The last release without a release report.
const TOO_OLD: (u32, u32) = (26, 4);

fn is_new_enough(version: &str, has_hotkeys: bool) -> bool {
    has_hotkeys || parse_version(version).is_some_and(|v| v > TOO_OLD)
}

// ----------------------------------------------------------------- windows

fn pair(v: Option<&Value>) -> Option<(f64, f64)> {
    let v = v?;
    Some((v.get(0)?.as_f64()?, v.get(1)?.as_f64()?))
}

struct Output {
    area: Rect,
    scale: f64,
}

/// Workspace id -> its output.
fn parse_outputs(outputs: &Value, workspaces: &Value) -> BTreeMap<u64, Output> {
    let output = |name: &str| {
        let l = outputs.get(name)?.get("logical")?;
        let n = |k: &str| i32::try_from(l.get(k)?.as_i64()?).ok();
        Some(Output {
            area: Rect {
                x: n("x")?,
                y: n("y")?,
                width: n("width")?,
                height: n("height")?,
            },
            scale: l.get("scale")?.as_f64().filter(|s| *s > 0.0)?,
        })
    };
    workspaces
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| Some((w.get("id")?.as_u64()?, output(w.get("output")?.as_str()?)?)))
        .collect()
}

fn parse_window(w: &Value, outputs: &BTreeMap<u64, Output>) -> Option<Win> {
    let text = |k: &str| {
        w.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let on = w
        .get("workspace_id")
        .and_then(Value::as_u64)
        .and_then(|id| outputs.get(&id));
    // Only floating windows have a position in some versions.
    let layout = |k: &str| pair(w.pointer(&format!("/layout/{k}")));
    let rect = (|| {
        let (o, (x, y)) = (on?, layout("tile_pos_in_workspace_view")?);
        let (dx, dy) = layout("window_offset_in_tile").unwrap_or_default();
        let (width, height) = layout("window_size")?;
        let r = Rect {
            x: o.area.x + (x + dx).round() as i32,
            y: o.area.y + (y + dy).round() as i32,
            width: width as i32,
            height: height as i32,
        };
        (r.width > 0 && r.height > 0).then_some(r)
    })();
    Some(Win {
        id: w.get("id")?.as_u64().filter(|id| *id > 0)?,
        pid: w
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0),
        app_id: text("app_id"),
        instance: None,
        title: text("title"),
        rect,
        content: rect,
        scale: on.map_or(1.0, |o| o.scale),
        // niri does not tell what panels take: its own rule places the card.
        workarea: None,
    })
}

struct NiriWindows {
    sock: PathBuf,
}

impl NiriWindows {
    fn outputs(&self) -> Result<BTreeMap<u64, Output>> {
        Ok(parse_outputs(
            &ask(&self.sock, "Outputs")?,
            &ask(&self.sock, "Workspaces")?,
        ))
    }
}

impl Windows for NiriWindows {
    /// niri names none while a launcher or the lock screen has the keyboard.
    fn focused(&self) -> Result<Option<Win>> {
        let w = ask(&self.sock, "FocusedWindow")?;
        if w.is_null() {
            return Ok(None);
        }
        Ok(parse_window(&w, &self.outputs()?))
    }

    fn list(&self) -> Result<Vec<Win>> {
        let outputs = self.outputs()?;
        let all = ask(&self.sock, "Windows")?;
        let all = all.as_array().into_iter().flatten();
        Ok(all.filter_map(|w| parse_window(w, &outputs)).collect())
    }

    /// niri answers the same when there is no such window.
    fn focus(&self, id: u64) -> Result<()> {
        act(&self.sock, "FocusWindow", json!({ "id": id }))?;
        let now = ask(&self.sock, "FocusedWindow")?;
        if now.get("id").and_then(Value::as_u64) != Some(id) {
            bail!("niri did not give window {id} the focus");
        }
        Ok(())
    }

    fn position_layout(&self) -> Option<usize> {
        let l = ask(&self.sock, "KeyboardLayouts").ok()?;
        l.get("current_idx")?.as_u64()?.try_into().ok()
    }
}

pub fn windows(sock: &Path) -> Arc<dyn Windows> {
    Arc::new(NiriWindows {
        sock: sock.to_owned(),
    })
}

// --------------------------------------------------- the user's configuration

/// niri's own: arguments and environment of the process behind the socket.
struct NiriProcess {
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl NiriProcess {
    /// What cannot be read is as in this process: both belong to one session.
    fn of(sock: &Path) -> Self {
        let pid = crate::ax::connect(sock)
            .ok()
            .and_then(|s| crate::abort::sway::peer_pid(&s));
        let read = |what: &str| {
            let raw = std::fs::read(format!("/proc/{}/{what}", pid?)).ok()?;
            let parts = raw.split(|b| *b == 0).filter(|p| !p.is_empty());
            Some(
                parts
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect::<Vec<_>>(),
            )
        };
        let env = read("environ").map_or_else(
            || {
                let text = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
                std::env::vars_os()
                    .map(|(k, v)| (text(k), text(v)))
                    .collect()
            },
            |all| {
                all.iter()
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect()
            },
        );
        Self {
            args: read("cmdline").unwrap_or_default(),
            env,
        }
    }

    fn dir(&self, name: &str) -> Option<PathBuf> {
        self.env
            .get(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }

    /// The main configuration file, by niri's rules.
    fn config(&self) -> PathBuf {
        let mut args = self.args.iter().skip(1);
        let mut named = None;
        while let Some(a) = args.next() {
            match a.as_str() {
                "--" => break,
                "-c" | "--config" => named = args.next().cloned(),
                a => {
                    if let Some(p) = a.strip_prefix("--config=") {
                        named = Some(p.to_owned());
                    }
                }
            }
        }
        if let Some(p) = named.or_else(|| self.env.get("NIRI_CONFIG").cloned()) {
            return PathBuf::from(p);
        }
        let system = PathBuf::from("/etc/niri/config.kdl");
        let user = self
            .dir("XDG_CONFIG_HOME")
            .or_else(|| Some(self.dir("HOME")?.join(".config")))
            .map(|d| d.join("niri/config.kdl"));
        match user {
            Some(u) if u.exists() || !system.exists() => u,
            _ => system,
        }
    }
}

/// The user's configuration, and the setup step while the line is missing.
struct Seen {
    /// `None`: it cannot be read.
    user: Option<UserConf>,
    step: Option<Setup>,
}

impl Seen {
    fn look(sock: &Path) -> Result<Self> {
        let ours = our_file()?;
        let niri = NiriProcess::of(sock);
        let (main, home) = (niri.config(), niri.dir("HOME"));
        let user = UserConf::read(&main, home.as_deref(), &ours);
        let there = user.as_ref().is_some_and(|u| u.includes_us);
        Ok(Self {
            step: (!there).then(|| include_step(&main, home.as_deref(), &ours)),
            user,
        })
    }
}

/// Safe in a shell command without quotes.
fn is_plain(path: &str) -> bool {
    path.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b))
}

/// Without opening it: closing a file that was open for writing looks like a
/// change to whoever watches it.
fn is_writable(path: &Path) -> bool {
    std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|p| {
        // SAFETY: a valid C string that outlives the call.
        unsafe { libc::access(p.as_ptr(), libc::W_OK) == 0 }
    })
}

fn include_step(main: &Path, home: Option<&Path>, ours: &Path) -> Setup {
    let line = conf::include_line(ours);
    let shown = home
        .and_then(|h| Some(format!("~/{}", main.strip_prefix(h).ok()?.display())))
        .unwrap_or_else(|| main.display().to_string());
    // Where the configuration is generated (NixOS) only the text helps.
    let writable = is_writable(main);
    let command = (writable && is_plain(&shown) && is_plain(&ours.to_string_lossy()))
        .then(|| format!("printf '\\n%s\\n' '{line}' >> {shown}"));
    Setup {
        id: "niri-include",
        unlocks: &["keys", "hud"],
        run: false,
        text: format!(
            "Add this line at the end of your niri configuration ({shown}): {line}. It lets Claude add the Quick write keys while Quick write is on; niri notices the change by itself."
        ),
        command,
    }
}

// ------------------------------------------------------------ shared record

/// `$XDG_RUNTIME_DIR/claude-quick-write/niri.kdl`
fn our_file() -> Result<PathBuf> {
    let dir = record_dir()?;
    let base = dir.ancestors().nth(2).context("the runtime directory")?;
    Ok(base.join(conf::FILE))
}

/// One for all niris of the user: they all include the same file.
pub fn record_dir() -> Result<PathBuf> {
    records::dir("niri", "all")
}

/// Whose signals are ours.
fn instance(sock: &Path) -> String {
    crate::abort::sway_instance_key(sock)
}

/// What one process has in the file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    program: String,
    /// Hold keys, then taken keys.
    binds: Vec<Bind>,
    /// While a hold key is down.
    watch: Vec<Bind>,
    /// App id and title of the card.
    card: Option<(String, String)>,
}

pub fn has_dead(dir: &Path) -> bool {
    records::read_all::<Data>(dir)
        .iter()
        .any(|e| !e.alive && !e.guarded)
}

/// Write the file from the records, without those of killed processes. `true`:
/// it changed. Call with the lock held.
fn write_file(records: &Records, all: Vec<records::Entry<Data>>) -> Result<bool> {
    let mut data: Vec<Data> = Vec::new();
    for e in all {
        if e.alive || e.guarded {
            data.push(e.data);
        } else {
            super::log(format!(
                "removing keys left by a killed process ({})",
                e.pid
            ));
            records.remove(e.pid);
            let _ = std::fs::remove_file(signal_socket(&record_dir()?, e.pid));
        }
    }
    // The order says what counts when two want the same key.
    let is_hold = |b: &&Bind| matches!(b.kind, conf::Kind::Hold(..));
    let holds = data.iter().flat_map(|d| d.binds.iter().filter(is_hold));
    let taken = data
        .iter()
        .flat_map(|d| d.binds.iter().filter(|b| !is_hold(b)));
    let watch = data.iter().flat_map(|d| &d.watch);
    let binds: Vec<&Bind> = holds.chain(taken).chain(watch).collect();
    let mut cards: Vec<HudMatch> = Vec::new();
    for (app_id, title) in data.iter().filter_map(|d| d.card.clone()) {
        if !cards.iter().any(|c| c.app_id == app_id && c.title == title) {
            cards.push(HudMatch { app_id, title });
        }
    }
    let program = data
        .iter()
        .map(|d| d.program.as_str())
        .find(|p| Path::new(p).exists())
        .unwrap_or_default();
    let text = conf::render(program, &binds, &cards);
    let file = our_file()?;
    if std::fs::read_to_string(&file).is_ok_and(|t| t == text) {
        return Ok(false);
    }
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, file)?;
    Ok(true)
}

fn load(sock: &Path) -> Result<()> {
    act(sock, "LoadConfigFile", json!({ "path": null }))
}

/// The end of process `me`, run by its guard. The file matters also when niri is
/// gone: the next one would read it.
pub fn finish(
    sock: &Path,
    dir: &Path,
    me: records::Process,
    guard: Option<records::Process>,
) -> Result<()> {
    let records = Records::open(dir, std::process::id(), None)?;
    let _lock = records.lock()?;
    if records.all::<Data>().iter().all(|e| !e.is_for(me, guard)) {
        return Ok(());
    }
    records.remove(me.pid);
    let _ = std::fs::remove_file(signal_socket(dir, me.pid));
    if write_file(&records, records.all())? {
        // niri looks at the file twice a second anyway.
        let _ = load(sock);
    }
    Ok(())
}

// ----------------------------------------------------------------- signals

fn signal_socket(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.sock"))
}

fn monotonic() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid clock and a valid pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// `quick-write-signal`: started by niri for a key edge. `words` go to every
/// running `quick-write`.
pub fn signal(words: &[String]) -> ExitCode {
    let at = monotonic().as_micros();
    let send = || -> Result<bool> {
        let sock = socket().context("NIRI_SOCKET is not set")?;
        let dir = record_dir()?;
        let text = format!("{} {at} {}", instance(&sock), words.join(" "));
        let s = UnixDatagram::unbound()?;
        s.set_nonblocking(true)?;
        let mut reached = false;
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_some_and(|x| x == "sock") {
                reached |= s.send_to(text.as_bytes(), &path).is_ok();
            }
        }
        if !reached {
            // Nobody is left: give the keys back.
            let records = Records::open(&dir, std::process::id(), None)?;
            let _lock = records.lock()?;
            if write_file(&records, records.all())? {
                load(&sock)?;
            }
        }
        Ok(reached)
    };
    match send() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            super::log(format!("signal: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

/// How long an `up` that overtook its `down` waits for it.
const EARLY: Duration = Duration::from_secs(2);

/// Puts the edges of each key back in order: press and release come from two
/// programs that niri started one after the other.
#[derive(Default)]
struct Edges {
    down: BTreeSet<String>,
    early: BTreeMap<String, Instant>,
}

impl Edges {
    /// What really happened, in order.
    fn sort(&mut self, key: &str, down: bool, at: Instant) -> Vec<(bool, Instant)> {
        if down {
            let up = self.early.remove(key);
            return match up.filter(|t| at.saturating_duration_since(*t) < EARLY) {
                Some(up) => vec![(true, at), (false, up.max(at))],
                None => {
                    self.down.insert(key.to_owned());
                    vec![(true, at)]
                }
            };
        }
        if self.down.remove(key) {
            return vec![(false, at)];
        }
        self.early.insert(key.to_owned(), at);
        Vec::new()
    }

    /// The words of a signal, without the instance and the time.
    fn read(&mut self, words: &[&str], at: Instant) -> Vec<(Raw, Instant)> {
        let (Some((edge, key)), true) = (words.split_first(), words.len() < 6) else {
            return Vec::new();
        };
        let down = match *edge {
            "down" => true,
            "up" => false,
            _ => return Vec::new(),
        };
        let code = |s: &str| HoldKey::from_code(s.parse().ok()?);
        match key {
            ["stray"] if down => vec![(Raw::Key(KeyEvent::Stray), at)],
            ["hold", k, with] => {
                let Some(key) = code(k) else {
                    return Vec::new();
                };
                let mut press = KeyEvent::Press {
                    key,
                    with: code(with),
                };
                // AltGr in a pair: niri has one binding for both orders.
                if let Some(first) = code(with)
                    && !self.down.contains(&format!("hold {with} -"))
                    && self.down.contains(&format!("hold {k} -"))
                {
                    press = KeyEvent::Press {
                        key: first,
                        with: Some(key),
                    };
                }
                self.sort(&format!("hold {k} {with}"), down, at)
                    .into_iter()
                    .map(|(d, at)| (Raw::Key(if d { press } else { KeyEvent::Release }), at))
                    .collect()
            }
            [kind @ ("taken" | "taken-held"), vk] => {
                let Some(key) = conf::SWALLOW_KEYS.into_iter().find(|k| k.vk() == *vk) else {
                    return Vec::new();
                };
                // Under a hold key that is no modifier it is the same binding as
                // without one.
                let held = self.down.iter().any(|k| k.starts_with("hold "));
                let ends = down && (*kind == "taken-held" || held);
                let edges = self.sort(&format!("taken {vk}"), down, at);
                let stray = ends.then_some((Raw::Key(KeyEvent::Stray), at));
                let edges = edges
                    .into_iter()
                    .map(|(d, at)| (Raw::Swallowed(key, d), at));
                stray.into_iter().chain(edges).collect()
            }
            _ => Vec::new(),
        }
    }
}

/// One datagram -> instance, time and words.
fn parse_signal(text: &str) -> Option<(&str, Instant, Vec<&str>)> {
    let mut words = text.split_whitespace();
    let instance = words.next()?;
    let at = Duration::from_micros(words.next()?.parse().ok()?);
    let ago = monotonic().saturating_sub(at);
    let now = Instant::now();
    Some((
        instance,
        now.checked_sub(ago).unwrap_or(now),
        words.collect(),
    ))
}

// ------------------------------------------------------------------ events

/// Reloads of the configuration.
#[derive(Default)]
struct Loads {
    seen: u64,
    /// Asked for by this process and not seen yet.
    owed: u64,
    /// The last one failed.
    failed: bool,
}

#[derive(Default)]
struct Shared {
    loads: Mutex<Loads>,
    changed: Condvar,
}

impl Shared {
    fn loads(&self) -> MutexGuard<'_, Loads> {
        self.loads.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `true`: one this process asked for.
    fn loaded(&self, failed: bool) -> bool {
        let mut l = self.loads();
        l.seen += 1;
        l.failed = failed;
        let ours = l.owed > 0;
        l.owed = l.owed.saturating_sub(1);
        self.changed.notify_all();
        ours
    }

    /// Wait until `target` reloads were seen. Did the last one work?
    fn wait(&self, target: u64, limit: Duration) -> Result<bool> {
        let until = |l: &mut Loads| l.seen < target;
        let (l, late) = self
            .changed
            .wait_timeout_while(self.loads(), limit, until)
            .unwrap_or_else(|p| p.into_inner());
        if late.timed_out() {
            bail!("niri did not read its configuration in time");
        }
        Ok(!l.failed)
    }
}

/// `layouts`: the configured keyboard layouts so far.
fn parse_event(e: &Value, card: &str, layouts: &mut Option<Value>) -> Vec<Raw> {
    let Some((name, body)) = e.as_object().and_then(|o| o.iter().next()) else {
        return Vec::new();
    };
    match name.as_str() {
        "WindowOpenedOrChanged" => {
            let title = body.pointer("/window/title").and_then(Value::as_str);
            let new = (title == Some(card)).then_some(Raw::Mapped);
            new.into_iter().chain([Raw::Focus]).collect()
        }
        "WindowFocusChanged" | "WindowClosed" | "WindowsChanged" | "WorkspaceActivated" => {
            vec![Raw::Focus]
        }
        "KeyboardLayoutsChanged" => {
            let now = body.pointer("/keyboard_layouts/names").cloned();
            let old = std::mem::replace(layouts, now);
            // The first one only says what there is.
            let news = old.is_some() && old != *layouts;
            news.then_some(Raw::Refresh(Refresh::Reload))
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

fn subscribe(sock: &Path) -> Result<BufReader<UnixStream>> {
    let mut s = crate::ax::connect(sock).context("connect NIRI_SOCKET")?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.write_all(b"\"EventStream\"\n")?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)?;
    if !line.contains("Ok") {
        bail!("niri refused the event stream");
    }
    r.get_ref().set_read_timeout(None)?;
    Ok(r)
}

type SharedSink = Arc<Mutex<RawSink>>;

fn emit(sink: &SharedSink, raw: Raw, at: Instant) {
    (sink.lock().unwrap_or_else(|p| p.into_inner()))(raw, at);
}

fn read_events(mut events: BufReader<UnixStream>, card: &str, shared: &Shared, sink: &SharedSink) {
    let mut layouts = None;
    let mut line = String::new();
    loop {
        line.clear();
        let why = match events.read_line(&mut line) {
            Ok(1..) => None,
            Ok(0) => Some("niri closed the connection".to_owned()),
            Err(e) => Some(format!("niri's events: {e}")),
        };
        let now = Instant::now();
        if let Some(why) = why {
            emit(sink, Raw::Lost(why), now);
            return;
        }
        let Ok(e) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(l) = e.get("ConfigLoaded") {
            let failed = l.get("failed").and_then(Value::as_bool) == Some(true);
            // The user may have changed something that concerns us.
            if !shared.loaded(failed) {
                emit(sink, Raw::Refresh(Refresh::Retry), now);
            }
            continue;
        }
        for raw in parse_event(&e, card, &mut layouts) {
            emit(sink, raw, now);
        }
    }
}

fn read_signals(s: &UnixDatagram, instance: &str, sink: &SharedSink) {
    let mut edges = Edges::default();
    let mut buf = [0u8; 256];
    while let Ok(n) = s.recv(&mut buf) {
        if n == 0 {
            // Shut down.
            return;
        }
        let Ok(text) = std::str::from_utf8(&buf[..n]) else {
            continue;
        };
        if let Some((from, at, words)) = parse_signal(text)
            && from == instance
        {
            for (raw, at) in edges.read(&words, at) {
                emit(sink, raw, at);
            }
        }
    }
}

// ----------------------------------------------------------------- backend

/// What users should know, in their words.
pub fn notes() -> Vec<String> {
    [
        "While you hold a function key, only Escape (unless your niri configuration uses it) and another Quick write key cancel the dictation, not other keys or mouse buttons. With Ctrl, Shift or Alt as the Quick write key, another key does cancel it, but not a mouse button or a key combination from your niri configuration.",
        "Above a fullscreen app niri shows only the Quick write card for Type. The bar for Dictate and Speak and the draft that Speak shows are hidden there; a dictation is still written.",
        "A click on the Quick write bar, or in the area around it (about 500 by 600 pixels), does not reach the app below.",
        "niri reads its configuration again when a dictation or a Quick write card starts and ends, and two more times at every press of Ctrl, Shift or Alt as the Quick write key, also a short one or one in a key combination such as Ctrl+C. If your desktop shell shows a message each time, turn that message off in the shell's settings.",
        "If Ctrl, Shift or Alt is your Quick write key, every press of it, also a short one or one in a key combination such as Ctrl+C, takes away shortcuts that other apps registered themselves with the same modifier, and some of those apps have to be restarted to get them back. Function keys do not do this. Shortcuts in your niri configuration are not affected.",
        "A shortcut that another app registered itself on a Quick write key, such as F8, is taken away as soon as Quick write is on. A card that uses Page Up, Page Down or Ctrl+Return takes away such a shortcut on that key too, until the app is restarted.",
        "In apps that run through XWayland, dictation is copied instead of typed: niri does not tell which app such a window belongs to.",
    ]
    .map(str::to_owned)
    .into()
}

/// Can this niri be served? With the setup step that is open. Read-only.
pub fn look(sock: &Path) -> Result<Vec<Setup>> {
    let version = ask(sock, "Version").context("niri does not answer")?;
    let version = version.as_str().unwrap_or_default();
    let hotkeys = || {
        crate::ax::with_deadline(TIMEOUT, || Conn::connect().ok())
            .is_some_and(|c| c.globals.xx_hotkey.is_some())
    };
    if !is_new_enough(version, false) && !is_new_enough(version, hotkeys()) {
        let number = version.split_whitespace().next().unwrap_or("unknown");
        bail!(
            "Quick write needs a newer niri than this one ({number}): up to version 26.04 niri cannot tell when a key is released"
        );
    }
    Ok(Seen::look(sock)?.step.into_iter().collect())
}

/// The caps of niri, `clipboard` and `field` being for the caller.
pub fn caps(setup: Vec<Setup>, more: Option<&str>) -> Caps {
    let ready = setup.is_empty() && more.is_none();
    Caps {
        keys: if ready { "modifier" } else { "none" },
        stray: true,
        swallow: true,
        clipboard: false,
        hud: if setup.is_empty() { "managed" } else { "none" },
        hud_over_fullscreen: false,
        window: true,
        field: false,
        hold_keys: HoldKeys {
            defaults: Some(json!({
                "dictate": DEFAULTS[0],
                "talk": DEFAULTS[1],
                "card": DEFAULTS[2],
            })),
            ..HoldKeys::new(&[
                ("right-modifier", "shared"),
                ("left-modifier", "shared"),
                ("modifier-pair", "shared"),
                ("function", "taken"),
                ("function-high", "taken"),
            ])
        },
        notes: more.map(str::to_owned).into_iter().chain(notes()).collect(),
        setup,
    }
}

const USERS_ERROR: &str =
    "your niri configuration has an error; niri ignores all changes until it is corrected";

/// Where the card's bottom centre is, as niri placed it.
struct Anchor {
    id: u64,
    middle: i32,
    bottom: i32,
}

pub struct Niri {
    sock: PathBuf,
    hud: HudMatch,
    records: Records,
    windows: Arc<dyn Windows>,
    shared: Arc<Shared>,
    events: UnixStream,
    signals: UnixDatagram,
    mine: Data,
    seen: Seen,
    /// niri did not take the file; why, for users.
    problem: Option<String>,
    roles: Roles,
    taken: Vec<SwallowKey>,
    /// The hold keys that are down, while the others are watched.
    held: Combo,
    names: Names,
    /// See [`Backend::bound_again`].
    news: Option<KeyReport>,
    symbols: BTreeSet<String>,
    anchor: Option<Anchor>,
    /// The card may have the focus.
    open: bool,
    cleaned: Instant,
    /// The file is not as it should be; `tick` tries again.
    dirty: bool,
    released: bool,
}

impl Niri {
    pub fn start(
        sock: PathBuf,
        hud: HudMatch,
        guard: Option<records::Process>,
        sink: RawSink,
    ) -> Result<Self> {
        let events = subscribe(&sock)?;
        let dir = record_dir()?;
        let me = std::process::id();
        let records = Records::open(&dir, me, guard)?;
        let path = signal_socket(&dir, me);
        let _ = std::fs::remove_file(&path);
        // Before any binding can send something.
        let signals = UnixDatagram::bind(&path).context("the socket for key signals")?;
        let program = std::env::current_exe().context("the path of this program")?;
        // After an update of the package.
        let program = program.to_string_lossy();
        let program = program.strip_suffix(" (deleted)").unwrap_or(&program);
        let backend = Self {
            seen: Seen::look(&sock)?,
            windows: windows(&sock),
            shared: Arc::default(),
            events: events.get_ref().try_clone()?,
            signals: signals.try_clone()?,
            mine: Data {
                program: program.to_owned(),
                ..Data::default()
            },
            problem: None,
            roles: Roles::default(),
            taken: Vec::new(),
            held: Combo::new(),
            names: key_names::default_names(),
            news: None,
            symbols: conf::default_symbols(),
            anchor: None,
            open: false,
            cleaned: Instant::now(),
            dirty: false,
            released: false,
            hud,
            records,
            sock,
        };
        let sink: SharedSink = Arc::new(Mutex::new(sink));
        let (to, shared) = (sink.clone(), backend.shared.clone());
        let card = backend.hud.title.clone();
        std::thread::Builder::new()
            .name("niri-events".into())
            .spawn(move || read_events(events, &card, &shared, &to))?;
        let key = instance(&backend.sock);
        std::thread::Builder::new()
            .name("niri-keys".into())
            .spawn(move || read_signals(&signals, &key, &sink))?;
        Ok(backend)
    }

    /// Bring record and file up to date. The reload to wait for, if one was
    /// needed.
    fn write(&mut self) -> Result<Option<u64>> {
        self.dirty = true;
        let _lock = self.records.lock()?;
        self.records.write(&self.mine)?;
        let changed = write_file(&self.records, self.records.all())?;
        self.dirty = false;
        if !changed {
            return Ok(None);
        }
        let target = {
            let mut l = self.shared.loads();
            l.owed += 1;
            l.seen + l.owed
        };
        // Without it niri notices the file by itself, half a second later.
        if let Err(e) = load(&self.sock) {
            let mut l = self.shared.loads();
            l.owed = l.owed.saturating_sub(1);
            return Err(e);
        }
        Ok(Some(target))
    }

    /// [`Self::write`], and niri has it.
    fn sync(&mut self) -> Result<()> {
        let Some(target) = self.write()? else {
            // It is there already, but a configuration with an error does not count.
            if self.shared.loads().failed {
                self.problem = Some(USERS_ERROR.into());
                bail!("{USERS_ERROR}");
            }
            self.problem = None;
            return Ok(());
        };
        if self.shared.wait(target, crate::ax::patient(LOAD_WAIT))? {
            self.problem = None;
            return Ok(());
        }
        // Whose fault is it? niri goes on with what it had.
        let nothing = Data {
            program: self.mine.program.clone(),
            ..Data::default()
        };
        let mine = std::mem::replace(&mut self.mine, nothing);
        let alone = match self.write()? {
            Some(t) => self.shared.wait(t, crate::ax::patient(LOAD_WAIT))?,
            None => false,
        };
        let why = if alone {
            "this version of niri does not accept the key bindings of Quick write"
        } else {
            self.mine = mine;
            USERS_ERROR
        };
        self.problem = Some(why.into());
        bail!("{why}")
    }

    fn read_keymap(&mut self) {
        let read = || layout_symbols().ok();
        if let Some(keymap) = crate::ax::with_deadline(Duration::from_millis(500), read) {
            self.names = key_names::names_in(&keymap);
            self.symbols = conf::symbols_in(&keymap);
        }
    }

    fn free(&self, b: &Bind) -> bool {
        let user = self.seen.user.as_ref();
        user.is_some_and(|u| u.taken(&b.key).is_none())
    }

    /// Why `role`'s keys cannot be bound.
    fn refusal(&self, combo: &Combo, binds: &[Bind]) -> Option<Refused> {
        let plain = |why: &str| Some(why.to_owned().into());
        let Some(user) = &self.seen.user else {
            return plain("your niri configuration could not be read");
        };
        if self.seen.step.is_some() {
            return plain("a line is missing in your niri configuration");
        }
        if let Some(why) = key_names::refusal(&self.names, combo) {
            return Some(why);
        }
        let hit = binds.iter().find_map(|b| user.taken(&b.key))?;
        Some(Refused::owned(&hold::label(combo), "niri", &hit.shown))
    }

    fn bind_keys(&mut self) -> KeyReport {
        let mut report = KeyReport::default();
        let mut ok = Roles::default();
        for (role, combo) in self.roles.0.clone() {
            let alone = Roles(BTreeMap::from([(role, combo.clone())]));
            match self.refusal(&combo, &conf::hold_binds(&alone, &self.names)) {
                Some(why) => drop(report.refused.insert(role, why)),
                None => {
                    report.bound.push(role);
                    ok.0.insert(role, combo);
                }
            }
        }
        self.mine.binds = conf::hold_binds(&ok, &self.names);
        let taken = self.taken.iter().map(|k| conf::swallow_bind(*k));
        let taken: Vec<Bind> = taken.filter(|b| self.free(b)).collect();
        self.mine.binds.extend(taken);
        if let Err(e) = self.sync() {
            report.fail(&format!("{e:#}"));
        }
        report
    }

    /// Read the configuration and the keymap again.
    fn reread(&mut self) -> KeyReport {
        match Seen::look(&self.sock) {
            Ok(s) => self.seen = s,
            Err(e) => super::log(format!("the niri configuration: {e:#}")),
        }
        self.read_keymap();
        self.bind_keys()
    }

    fn drop_watch(&mut self) -> Result<()> {
        if self.mine.watch.is_empty() {
            return Ok(());
        }
        self.mine.watch.clear();
        self.write().map(drop)
    }
}

fn layout_symbols() -> Result<Vec<(u32, Vec<String>)>> {
    crate::input::layout::key_symbols(&Conn::connect()?)
}

impl Backend for Niri {
    fn caps(&self) -> Caps {
        caps(
            self.seen.step.clone().into_iter().collect(),
            self.problem.as_deref(),
        )
    }

    fn set_keys(&mut self, roles: &Roles) -> KeyReport {
        self.roles = roles.clone();
        self.read_keymap();
        self.bind_keys()
    }

    fn recheck(&mut self) -> KeyReport {
        self.reread()
    }

    fn bound_again(&mut self) -> Option<KeyReport> {
        self.news.take()
    }

    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()> {
        // Watching takes shortcuts from other applications (see the top). The
        // release of a key that is no modifier comes in any case, so such a
        // hold can go without.
        if !held.iter().any(|k| k.is_modifier()) {
            return Ok(());
        }
        self.held = held.clone();
        let all = conf::watch_binds(held, &self.names, &self.symbols, &self.taken);
        self.mine.watch = all.into_iter().filter(|b| self.free(b)).collect();
        let left = crate::ax::patient(WATCH_LATE).saturating_sub(pressed.elapsed());
        let done = self.write().and_then(|t| match t {
            Some(t) => self.shared.wait(t, left),
            None => Ok(true),
        });
        match done {
            Ok(true) => Ok(()),
            Ok(false) => bail!("niri did not take the bindings for the other keys"),
            Err(e) => Err(e.context("the other keys cannot be watched")),
        }
    }

    fn unwatch(&mut self) {
        if let Err(e) = self.drop_watch() {
            super::log(format!("the other keys: {e:#}"));
        }
    }

    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        let Some(user) = &self.seen.user else {
            bail!("your niri configuration could not be read");
        };
        let mut notes = Vec::new();
        let mut free = Vec::new();
        for key in keys {
            let bind = conf::swallow_bind(*key);
            if user.taken(&bind.key).is_some() {
                notes.push(format!(
                    "{} is bound in your niri configuration and is left alone",
                    bind.key
                ));
            } else {
                free.push(*key);
            }
        }
        if free != self.taken || self.dirty {
            let is_hold = |b: &Bind| matches!(b.kind, conf::Kind::Hold(..));
            self.mine.binds.retain(is_hold);
            self.mine
                .binds
                .extend(free.iter().map(|k| conf::swallow_bind(*k)));
            self.taken = free;
            if !self.mine.watch.is_empty() {
                // The card came up during a hold: its keys have the modifier on.
                let old = std::mem::take(&mut self.mine.watch);
                let strays = old
                    .into_iter()
                    .filter(|b| b.kind == conf::Kind::Stray)
                    .collect::<Vec<_>>();
                let new = conf::watch_binds(&self.held, &self.names, &BTreeSet::new(), &self.taken);
                self.mine.watch = new.into_iter().filter(|b| self.free(b)).collect();
                self.mine.watch.extend(strays);
            }
            self.sync()?;
        }
        Ok(notes)
    }

    fn hud_prepare(&mut self) -> Result<()> {
        self.mine.card = Some((self.hud.app_id.clone(), self.hud.title.clone()));
        self.sync()
    }

    /// niri's rule has put it at the bottom centre between the panels, a place
    /// only niri knows: remembered from the first look, and used when the card
    /// changed its size.
    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()> {
        let hud = self.windows.by_id(id)?;
        let Some(now) = hud.and_then(|w| w.rect) else {
            return Ok(());
        };
        if self.anchor.as_ref().is_none_or(|a| a.id != id) {
            self.anchor = Some(Anchor {
                id,
                middle: now.x + now.width / 2,
                bottom: now.y + now.height,
            });
        }
        let to = match &self.anchor {
            Some(a) if (x, y) == (now.x, now.y) => {
                (a.middle - now.width / 2, a.bottom - now.height)
            }
            _ => (x, y),
        };
        if to == (now.x, now.y) {
            return Ok(());
        }
        let by = |d: i32| json!({ "AdjustFixed": f64::from(d) });
        act(
            &self.sock,
            "MoveFloatingWindow",
            json!({ "id": id, "x": by(to.0 - now.x), "y": by(to.1 - now.y) }),
        )
    }

    fn hud_open(&mut self, open: bool) -> Result<()> {
        self.open = open;
        Ok(())
    }

    /// A click on a window focuses it on niri, also where the window takes no
    /// clicks. Not to another workspace: alone on an empty one the card has the
    /// focus from the start.
    fn hud_took_focus(&mut self, target: u64) -> bool {
        if self.open || target == 0 {
            return false;
        }
        let Ok(all) = ask(&self.sock, "Windows") else {
            return false;
        };
        let all = all.as_array().map(Vec::as_slice).unwrap_or_default();
        let workspace = |hit: &dyn Fn(&Value) -> bool| {
            let w = all.iter().find(|w| hit(w))?;
            w.get("workspace_id")?.as_u64()
        };
        let here = workspace(&|w| w.get("is_focused").and_then(Value::as_bool) == Some(true));
        let there = workspace(&|w| w.get("id").and_then(Value::as_u64) == Some(target));
        here.is_some() && here == there && self.windows.focus(target).is_ok()
    }

    /// While the session is locked no window has the focus.
    fn locked(&self) -> Option<bool> {
        if matches!(ask(&self.sock, "FocusedWindow"), Ok(w) if !w.is_null()) {
            return Some(false);
        }
        // niri tells logind, as the session's own compositor. A shell that locks
        // the screen itself shows up nowhere else.
        let runs = lockers::running(&lockers::ANY, "NIRI_SOCKET", &self.sock);
        Some(runs || lockers::logind_hint() == Some(true))
    }

    fn refresh(&mut self, _: Refresh) -> Vec<String> {
        let before = self.mine.binds.clone();
        let report = self.reread();
        self.news = Some(report.clone());
        // Only what is new.
        if before.iter().all(|b| self.mine.binds.contains(b)) {
            return Vec::new();
        }
        report.problems().collect()
    }

    fn set_guard(&mut self, guard: records::Process) -> Result<()> {
        let _lock = self.records.lock()?;
        self.records.set_guard(guard)
    }

    fn tick(&mut self) -> Vec<String> {
        if self.dirty
            && let Err(e) = self.write()
        {
            super::log(format!("still to do: {e:#}"));
        }
        if self.cleaned.elapsed() >= CLEAN_EVERY {
            self.cleaned = Instant::now();
            if record_dir().is_ok_and(|d| has_dead(&d))
                && let Err(e) = self.write()
            {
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
        let me = std::process::id();
        let clean = || -> Result<()> {
            let _lock = self.records.lock()?;
            let mut all = self.records.all::<Data>();
            all.retain(|e| e.pid != me);
            if write_file(&self.records, all)? {
                let _ = load(&self.sock);
            }
            self.records.remove(me);
            Ok(())
        };
        // Else the guard does it from the record.
        if let Err(e) = clean() {
            super::log(format!("removing the keys: {e:#}"));
        }
        if let Ok(dir) = record_dir() {
            let _ = std::fs::remove_file(signal_socket(&dir, me));
        }
        let _ = self.signals.shutdown(std::net::Shutdown::Both);
        let _ = self.events.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_names() {
        let is = |s: &str, d: &str| is_socket_of(Path::new(s), Path::new(d));
        assert!(is("/run/user/1/niri.wayland-1.33.sock", "wayland-1"));
        assert!(is("/run/niri.w-1.33.sock", "/run/w-1"));
        for other in [
            "niri.wayland-11.33.sock",
            "niri.wayland-1.sock",
            "niri.sock",
        ] {
            assert!(!is(other, "wayland-1"), "{other}");
        }
    }
}
