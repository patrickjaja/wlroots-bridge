//! `quick-write` against a mock sway socket: what happens to the binds when
//! replies get lost, locks are held, binds are refused, sway reloads and
//! processes are killed. The mock keeps the bind table the way sway does and
//! notices the one thing that crashes sway: a release bind that is freed while
//! its key is down.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{TempDir, Watcher, wait_for};
use serde_json::{Value, json};

/// Long: a busy machine must not fail a test.
const T: Duration = Duration::from_secs(30);
const KBD: &str = "1:1:kbd";
const HOLDS: &str = r#"{"id":1,"op":"set-keys","talk":"right-control+right-shift","card":"off","dictate":"right-control"}"#;

const ACTIVATE: &str = r#"{"id":99,"op":"activate"}"#;
const DEACTIVATE: &str = r#"{"id":98,"op":"deactivate"}"#;

/// `(bindsym/bindcode, flags without --no-repeat, combo)`, as sway compares.
type Key = (String, BTreeSet<String>, String);

fn is_mark(k: &Key) -> bool {
    k.1.iter().any(|f| f.contains("0:0:claude-quick-write-"))
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Close the connection instead of carrying the commands out.
    Drop,
    /// Carry them out, then close the connection.
    DropReply,
    Refuse,
    Slow(Duration),
}

#[derive(Default)]
struct State {
    binds: BTreeMap<Key, String>,
    config: String,
    /// Fault for every message that contains the text.
    fault: Option<(&'static str, Fault)>,
    /// Combos whose key is down.
    down: BTreeSet<String>,
    use_after_free: bool,
    /// Release binds of ours that were removed or replaced, for whatever
    /// keyboard: must stay 0.
    freed_releases: usize,
    /// Release binds of ours that were added.
    added_releases: usize,
    /// Messages with commands.
    commands: usize,
    /// Every other command.
    rules: Vec<String>,
    /// What reading the configuration takes.
    slow_config: Duration,
}

impl State {
    fn free(&mut self, k: &Key) {
        let ours = self.binds[k].contains("claude-qw");
        if k.1.contains("--release") && ours {
            self.freed_releases += 1;
            self.use_after_free |= self.down.contains(&k.2);
        }
    }

    fn command(&mut self, c: &str) -> bool {
        let c = c.strip_prefix("mode default ").unwrap_or(c);
        let mut words = c.split_whitespace();
        let verb = words.next().unwrap_or("");
        let (family, remove) = match verb {
            "bindsym" | "bindcode" => (verb, false),
            "unbindsym" => ("bindsym", true),
            "unbindcode" => ("bindcode", true),
            _ => {
                self.rules.push(c.to_owned());
                return true;
            }
        };
        let mut flags = BTreeSet::new();
        let combo = loop {
            match words.next() {
                Some("--no-repeat") => {}
                Some(f) if f.starts_with("--") => drop(flags.insert(f.to_owned())),
                Some(k) => break k.to_owned(),
                None => return false,
            }
        };
        let key = (family.to_owned(), flags, combo);
        if self.binds.contains_key(&key) {
            self.free(&key);
        }
        if remove {
            self.binds.remove(&key).is_some()
        } else {
            let run = words.collect::<Vec<_>>().join(" ");
            if key.1.contains("--release") && run.contains("claude-qw") && !is_mark(&key) {
                self.added_releases += 1;
            }
            self.binds.insert(key, run);
            true
        }
    }

    /// Ours, without the watch binds and the reload mark; a release bind ends in `^`.
    fn ours(&self) -> Vec<String> {
        self.binds
            .iter()
            .filter(|(k, run)| run.contains("claude-qw") && !run.ends_with("stray") && !is_mark(k))
            .map(|((_, f, c), _)| {
                let up = if f.contains("--release") { "^" } else { "" };
                format!("{c}{up}")
            })
            .collect()
    }

    fn presses(&self) -> Vec<String> {
        let mut all = self.ours();
        all.retain(|c| !c.ends_with('^'));
        all
    }

    fn watching(&self) -> usize {
        self.binds.values().filter(|r| r.ends_with("stray")).count()
    }
}

struct MockSway {
    rt: TempDir,
    state: Arc<Mutex<State>>,
    subs: Arc<Mutex<Vec<UnixStream>>>,
    /// A variable for the helper.
    limits: &'static str,
}

fn read_msg(c: &mut UnixStream) -> Option<(u32, String)> {
    let mut head = [0u8; 14];
    c.read_exact(&mut head).ok()?;
    let len = u32::from_ne_bytes(head[6..10].try_into().ok()?) as usize;
    let mut body = vec![0u8; len];
    c.read_exact(&mut body).ok()?;
    let ty = u32::from_ne_bytes(head[10..14].try_into().ok()?);
    Some((ty, String::from_utf8_lossy(&body).into_owned()))
}

fn write_msg(c: &mut UnixStream, ty: u32, v: &Value) {
    let _ = c.write_all(&message(ty, v));
}

fn message(ty: u32, v: &Value) -> Vec<u8> {
    let body = v.to_string();
    let mut m = b"i3-ipc".to_vec();
    m.extend_from_slice(&(body.len() as u32).to_ne_bytes());
    m.extend_from_slice(&ty.to_ne_bytes());
    m.extend_from_slice(body.as_bytes());
    m
}

fn serve(mut c: UnixStream, state: &Mutex<State>, subs: &Mutex<Vec<UnixStream>>) {
    while let Some((ty, body)) = read_msg(&mut c) {
        let reply = match ty {
            0 => {
                state.lock().unwrap().commands += 1;
                let fault = state
                    .lock()
                    .unwrap()
                    .fault
                    .filter(|(text, _)| body.contains(text))
                    .map(|(_, f)| f);
                match fault {
                    Some(Fault::Drop) => return,
                    Some(Fault::Slow(d)) => std::thread::sleep(d),
                    _ => {}
                }
                let mut st = state.lock().unwrap();
                let results: Vec<Value> = body
                    .split(';')
                    .map(|x| {
                        let ok = fault != Some(Fault::Refuse) && st.command(x.trim());
                        json!({"success": ok, "error": "no"})
                    })
                    .collect();
                if fault == Some(Fault::DropReply) {
                    return;
                }
                Value::Array(results)
            }
            2 => {
                subs.lock().unwrap().push(c.try_clone().unwrap());
                json!({"success": true})
            }
            4 => json!({"type": "root", "id": 1, "nodes": []}),
            7 => json!({"major": 1, "minor": 12}),
            9 => {
                let wait = state.lock().unwrap().slow_config;
                std::thread::sleep(wait);
                json!({"config": state.lock().unwrap().config})
            }
            12 => json!({"name": "default"}),
            100 => json!([{"type": "keyboard", "identifier": KBD, "name": "kbd"}]),
            _ => json!({}),
        };
        write_msg(&mut c, ty, &reply);
    }
}

impl MockSway {
    fn start(config: &str) -> Self {
        let rt = TempDir::new("q");
        let state = Arc::new(Mutex::new(State {
            config: config.to_owned(),
            ..State::default()
        }));
        let subs = Arc::new(Mutex::new(Vec::new()));
        let l = UnixListener::bind(rt.path().join("sway.sock")).unwrap();
        let (st, su) = (state.clone(), subs.clone());
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (st, su) = (st.clone(), su.clone());
                std::thread::spawn(move || serve(c, &st, &su));
            }
        });
        Self {
            rt,
            state,
            subs,
            limits: "WLROOTS_BRIDGE_TEST_QW_PATIENT",
        }
    }

    fn child(&self) -> Child {
        let mut c = self.passive();
        let r = c.ask(ACTIVATE);
        assert_eq!(r["ok"], true, "{r}");
        c
    }

    /// Another profile: activated.
    fn profile(&self, app_id: &str) -> Child {
        let mut c = Child {
            w: self.spawn_with(&["--app-id", app_id]),
        };
        c.until(|v| v["ev"] == "ready");
        assert_eq!(c.ask(ACTIVATE)["ok"], true);
        c
    }

    /// Started, not activated.
    fn passive(&self) -> Child {
        let c = Child { w: self.spawn() };
        assert_eq!(c.until(|v| v["ev"] == "ready")["proto"], 1);
        c
    }

    fn spawn(&self) -> Watcher {
        self.spawn_with(&[])
    }

    fn spawn_with(&self, more: &[&str]) -> Watcher {
        let me = std::process::id().to_string();
        let rt = self.rt.path().display().to_string();
        let sock = self.rt.path().join("sway.sock").display().to_string();
        let mut args = vec!["quick-write", "--own-pid", &me, "--hud-title", "T"];
        args.extend(more);
        Watcher::spawn_args(
            &args,
            &[
                ("XDG_RUNTIME_DIR", &rt),
                ("SWAYSOCK", &sock),
                ("DBUS_SESSION_BUS_ADDRESS", &format!("unix:path={rt}/bus")),
                // The limits of the helper itself are for a compositor that
                // hangs, not for a test on a busy machine.
                (self.limits, "1"),
            ],
        )
    }

    /// The real limits, for a test of one.
    fn short_limits(mut self) -> Self {
        self.limits = "SHORT_LIMITS";
        self
    }

    fn event(&self, ty: u32, v: &Value) {
        for c in self.subs.lock().unwrap().iter_mut() {
            write_msg(c, 0x8000_0000 | ty, v);
        }
    }

    /// The bind with this `nop` text runs.
    fn bind_runs(&self, tag: &str) {
        self.event(5, &json!({"change": "run", "binding": {"command": tag}}));
    }

    /// The binds of one key press: sway sends them together.
    fn one_key(&self, tags: &[&str]) {
        let mut all = Vec::new();
        for tag in tags {
            let v = json!({"change": "run", "binding": {"command": tag}});
            all.extend(message(0x8000_0000 | 5, &v));
        }
        for c in self.subs.lock().unwrap().iter_mut() {
            let _ = c.write_all(&all);
        }
    }

    fn press(&self, combo: &str) {
        self.state.lock().unwrap().down = BTreeSet::from([combo.to_owned()]);
        self.bind_runs(&format!("nop claude-qw down {combo}"));
    }

    fn release(&self, combo: &str) {
        self.state.lock().unwrap().down.clear();
        self.bind_runs(&format!("nop claude-qw up {combo}"));
    }

    fn fault(&self, f: Option<(&'static str, Fault)>) {
        self.state.lock().unwrap().fault = f;
    }

    fn ours(&self) -> Vec<String> {
        self.state.lock().unwrap().ours()
    }

    fn presses(&self) -> Vec<String> {
        self.state.lock().unwrap().presses()
    }

    /// `<pid>.json` files.
    fn records(&self) -> Vec<PathBuf> {
        self.instance()
            .map(|d| {
                std::fs::read_dir(d)
                    .unwrap()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "json"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn instance(&self) -> Option<PathBuf> {
        let base = self.rt.path().join("claude-quick-write/sway");
        std::fs::read_dir(base)
            .ok()?
            .flatten()
            .next()
            .map(|e| e.path())
    }

    /// Clean, and exactly these release binds are left.
    fn inert(&self, releases: &[&str]) {
        self.all_clean();
        std::thread::sleep(MS(1200));
        assert_eq!(self.ours(), releases);
    }

    fn guard_of(&self, pid: u32) -> u32 {
        let f = self.instance().unwrap().join(format!("{pid}.json"));
        let v: Value = serde_json::from_slice(&std::fs::read(f).unwrap()).unwrap();
        v["guard"]["pid"].as_u64().unwrap() as u32
    }

    /// Nothing is taken or reported any more. The release binds stay.
    fn all_clean(&self) {
        let done = || {
            self.presses().is_empty()
                && self.state.lock().unwrap().watching() == 0
                && self.records().is_empty()
        };
        assert!(
            wait_for(T, done),
            "left: {:?} {:?}",
            self.ours(),
            self.records()
        );
    }
}

/// The rule for every scenario of this file.
impl Drop for MockSway {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let st = self.state.lock().unwrap();
            assert_eq!(st.freed_releases, 0, "a release bind was freed");
            assert!(!st.use_after_free);
        }
    }
}

struct Child {
    w: Watcher,
}

fn key_line(v: &Value) -> Option<String> {
    let is_key = ["hold", "stray", "swallowed"].iter().any(|e| v["ev"] == *e);
    let what = v["key"].as_str().or(v["vk"].as_str()).unwrap_or("stray");
    is_key.then(|| format!("{what} {}", v["down"]))
}

impl Child {
    fn until(&self, want: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + T;
        while let Some(v) = self.w.next(end.saturating_duration_since(Instant::now())) {
            if want(&v) {
                return v;
            }
        }
        panic!("no such line; stderr:\n{}", self.w.stderr_text());
    }

    fn ask(&mut self, line: &str) -> Value {
        let id = serde_json::from_str::<Value>(line).unwrap()["id"].clone();
        self.w.send(line);
        self.until(|v| v["id"] == id)
    }

    fn set_keys(&mut self) {
        let r = self.ask(HOLDS);
        assert_eq!(r["result"]["bound"], json!(["dictate", "talk"]), "{r}");
    }

    fn swallow(&mut self, keys: &str) -> Value {
        self.ask(&format!(r#"{{"id":2,"op":"swallow","keys":[{keys}]}}"#))
    }

    /// Exactly these come next, however long that takes, and nothing with them.
    #[track_caller]
    fn lines(&self, want: &[&str]) {
        let end = Instant::now() + T;
        let (mut got, mut others) = (Vec::new(), Vec::new());
        while got.len() < want.len() && Instant::now() < end {
            if let Some(v) = self.w.next(MS(100)) {
                match key_line(&v) {
                    Some(l) => got.push(l),
                    None => others.push(v),
                }
            }
        }
        got.extend(self.key_lines(MS(30)));
        let said = self.w.stderr_text();
        assert_eq!(got, want, "{others:?} stderr:\n{said}");
    }

    /// `hold`, `stray` and `swallowed` lines within `d`.
    fn key_lines(&self, d: Duration) -> Vec<String> {
        let end = Instant::now() + d;
        let mut out = Vec::new();
        while let Some(v) = self.w.next(end.saturating_duration_since(Instant::now())) {
            out.extend(key_line(&v));
        }
        out
    }

    fn kill(&mut self) {
        self.w.child.kill().unwrap();
        self.w.child.wait().unwrap();
    }

    fn eof(&mut self) {
        self.w.close_stdin();
        assert!(self.w.wait(T).success());
    }
}

const MS: fn(u64) -> Duration = Duration::from_millis;

#[test]
fn a_hold_and_a_clean_exit() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    m.press("105");
    c.lines(&["dictate true"]);
    assert!(m.state.lock().unwrap().watching() > 200);
    m.release("105");
    c.lines(&["dictate false"]);
    let t = Instant::now();
    c.eof();
    assert!(t.elapsed() < MS(1500), "the exit does not wait for keys");
    assert!(m.presses().is_empty(), "nothing is taken any more at once");
    m.all_clean();
}

#[test]
fn a_key_that_goes_down_after_the_end() {
    // sway points at a release bind on every press, also without a press bind.
    for deactivate in [false, true] {
        let m = MockSway::start("");
        let mut c = m.child();
        c.set_keys();
        c.swallow(r#""return""#);
        if deactivate {
            assert_eq!(c.ask(DEACTIVATE)["ok"], true);
        } else {
            c.eof();
        }
        std::thread::sleep(MS(700));
        m.state.lock().unwrap().down = BTreeSet::from(["105".into(), "62".into()]);
        std::thread::sleep(MS(1500));
        assert!(!m.state.lock().unwrap().use_after_free);
        m.inert(&["105^", "62^", "Ctrl+62^", "Shift+105^"]);
    }
}

#[test]
fn both_profiles_bind_again_after_a_reload() {
    // Whoever is second must not replace what the first has just made; the
    // mock counts that.
    let m = MockSway::start("");
    let mut kids = [m.child(), m.child(), m.child()];
    for c in &mut kids {
        c.set_keys();
        c.swallow(r#""tab""#);
    }
    let before = m.ours();
    for _ in 0..5 {
        m.state.lock().unwrap().binds.clear();
        m.event(0, &json!({"change": "reload"}));
        assert!(wait_for(T, || m.ours() == before), "{:?}", m.ours());
        std::thread::sleep(MS(200));
    }
    assert_eq!(m.state.lock().unwrap().added_releases, 4 + 4 * 5);
}

#[test]
fn each_profile_brings_back_its_own_after_a_reload() {
    const PREPARE: &str = r#"{"id":4,"op":"hud","action":"prepare"}"#;
    let m = MockSway::start("");
    let mut a = m.profile("com.anthropic.Claude");
    let mut b = m.profile("com.anthropic.Claude-work");
    let mut quiet = m.profile("com.anthropic.Claude-quiet");
    a.set_keys();
    a.swallow(r#""escape""#);
    b.swallow(r#""tab""#);
    for c in [&mut a, &mut b] {
        assert_eq!(c.ask(PREPARE)["ok"], true);
    }
    let rules = |id: &str| {
        let end = format!("Claude{id}$\"");
        let st = m.state.lock().unwrap();
        st.rules.iter().filter(|r| r.contains(&end)).count()
    };
    let before = (m.ours(), rules(""), rules("-work"));
    assert!(before.1 > 0 && before.1 == before.2);
    assert_eq!(rules("-quiet"), 0);
    {
        let mut st = m.state.lock().unwrap();
        st.binds.clear();
        st.rules.clear();
    }
    m.event(0, &json!({"change": "reload"}));
    let now = || (m.ours(), rules(""), rules("-work"));
    assert!(wait_for(T, || now() == before), "{:?}", now());
    std::thread::sleep(MS(1200));
    assert_eq!(now(), before, "each once");
    assert_eq!(rules("-quiet"), 0, "it never had any");
    // Each reports and gives back only what it asked for.
    m.bind_runs("nop claude-qw sd tab");
    assert!(a.key_lines(MS(200)).is_empty());
    b.lines(&["tab true", "tab false"]);
    b.eof();
    assert_eq!(m.presses(), ["105", "62", "Ctrl+62", "Shift+105", "Escape"]);
    a.eof();
    quiet.eof();
    m.all_clean();
}

#[test]
fn starts_and_ends_at_the_same_time() {
    // Whoever reads the records and writes its own must not be overtaken.
    let m = MockSway::start("");
    let mut keeps = m.child();
    keeps.set_keys();
    let turn = |c: &mut Child| {
        for _ in 0..4 {
            c.set_keys();
            c.swallow(r#""escape","tab""#);
            assert_eq!(c.ask(DEACTIVATE)["ok"], true);
            assert_eq!(c.ask(ACTIVATE)["ok"], true);
        }
    };
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut c = m.child();
                turn(&mut c);
                c.eof();
            });
        }
    });
    assert!(wait_for(T, || m.records().len() == 1), "{:?}", m.records());
    assert_eq!(m.presses(), ["105", "62", "Ctrl+62", "Shift+105"], "kept");
    assert_eq!(m.state.lock().unwrap().added_releases, 4, "each once");
    m.press("105");
    keeps.lines(&["dictate true"]);
    m.release("105");
    keeps.eof();
    m.all_clean();
}

#[test]
fn a_taken_key_is_taken_from_a_hold_too() {
    let m = MockSway::start("bindsym Ctrl+Tab exec user\n");
    let mut c = m.child();
    c.set_keys();
    let has = |combo: &str, tag: &str| {
        let st = m.state.lock().unwrap();
        let find = |(k, run): (&Key, &String)| {
            k.2 == combo && k.1.len() == 1 && run == &format!("nop claude-qw sd {tag}")
        };
        st.binds.iter().any(find)
    };
    m.press("105");
    c.until(|v| v["ev"] == "hold");
    // Asked for during the hold, as the app does.
    assert_eq!(c.swallow(r#""escape","tab""#)["ok"], true);
    assert!(has("Escape", "escape") && has("Ctrl+Escape", "escape"));
    assert!(!has("Ctrl+Tab", "tab"), "sway runs the user's");
    m.one_key(&["nop claude-qw stray", "nop claude-qw sd escape"]);
    c.lines(&["stray null", "dictate false", "escape true", "escape false"]);
    m.release("105");
    assert!(wait_for(T, || !has("Ctrl+Escape", "escape")));
    assert!(has("Escape", "escape"));

    // Asked for before it. Ctrl+Return stays when it is wanted itself.
    c.swallow(r#""return","ctrl-return""#);
    for (hold, vk) in [(false, "ctrl-return"), (true, "return")] {
        // Nobody is that quick: within 50 ms it would be the key of before.
        std::thread::sleep(MS(100));
        m.press("105");
        if hold {
            c.until(|v| v["ev"] == "hold");
        }
        m.one_key(&["nop claude-qw stray", "nop claude-qw sd ctrl-return"]);
        m.release("105");
        let taken = [format!("{vk} true"), format!("{vk} false")];
        let mut want = if hold {
            vec!["stray null", "dictate false"]
        } else {
            Vec::new()
        };
        want.extend(taken.iter().map(String::as_str));
        c.lines(&want);
        assert!(has("Ctrl+Return", "ctrl-return"));
    }
    c.swallow(r#""return""#);
    assert!(!has("Ctrl+Return", "ctrl-return"));
    // The two-key hold.
    m.press("105");
    assert!(wait_for(T, || has("Ctrl+Return", "ctrl-return")));
    m.press("Ctrl+62");
    assert!(wait_for(T, || has("Ctrl+Shift+Return", "return")));
    c.kill();
    m.all_clean();
}

#[test]
fn a_lost_list_of_release_binds() {
    // Deleted, cut off, or of a build that knows nothing: sway still has them.
    for content in [None, Some("{"), Some("{}")] {
        for running in [false, true] {
            let m = MockSway::start("");
            let mut c = m.child();
            c.set_keys();
            let mut other = running.then(|| m.child());
            if !running {
                assert_eq!(c.ask(DEACTIVATE)["ok"], true);
            }
            let list = m.instance().unwrap().join("releases");
            match content {
                None => std::fs::remove_file(&list).unwrap(),
                Some(t) => std::fs::write(&list, t).unwrap(),
            }
            m.state.lock().unwrap().down = BTreeSet::from(["105".into()]);
            if !running {
                assert_eq!(c.ask(ACTIVATE)["ok"], true);
            }
            let who = other.as_mut().unwrap_or(&mut c);
            for _ in 0..2 {
                who.w.send(HOLDS);
                let r = who.until(|v| v["id"] == 1);
                assert_eq!(r["result"]["bound"], json!([]), "{r}");
                let why = r["result"]["refused"]["talk"].as_str().unwrap();
                assert!(why.contains("reload"), "{why}");
            }
            let caps = who.ask(r#"{"id":4,"op":"recheck"}"#)["result"]["caps"].clone();
            assert_eq!(caps["keys"], "none");
            assert_eq!(caps["setup"][0]["id"], "sway-reload");
            assert_eq!(caps["setup"][0]["for"], json!(["keys"]));
            // The card's keys need no release bind.
            assert_eq!(who.swallow(r#""escape""#)["ok"], true);
            assert_eq!(who.ask(r#"{"id":3,"op":"swallow-off"}"#)["ok"], true);
            {
                let st = m.state.lock().unwrap();
                assert_eq!(st.added_releases, 4);
                assert_eq!(st.freed_releases, 0);
            }
            // One that has its keys goes on, and can still take others.
            if running {
                m.press("105");
                c.lines(&["dictate true"]);
                m.release("105");
                assert_eq!(c.swallow(r#""return""#)["ok"], true);
            }
            m.state.lock().unwrap().binds.clear();
            m.event(0, &json!({"change": "reload"}));
            let who = other.as_mut().unwrap_or(&mut c);
            let caps = who.until(|v| v["ev"] == "caps" && v["caps"]["keys"] == "modifier");
            assert_eq!(caps["caps"]["setup"], json!([]));
            who.set_keys();
            assert_eq!(m.state.lock().unwrap().added_releases, 8);
        }
    }
}

#[test]
fn enter_goes_back_whatever_sway_answered() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    assert_eq!(c.swallow(r#""return""#)["ok"], true);
    // A look at the release binds is carried out and its answer gets lost.
    let mut other = m.child();
    m.fault(Some(("claude-quick-write-mark", Fault::DropReply)));
    other.ask(HOLDS);
    m.fault(None);
    let r = c.ask(r#"{"id":3,"op":"swallow-off"}"#);
    assert!(!m.presses().contains(&"Return".to_owned()), "{r}");
}

#[test]
fn a_closed_stderr_is_a_clean_end() {
    use std::process::{Command, Stdio};
    let m = MockSway::start("");
    let mut p = Command::new(common::BIN)
        .args(["quick-write", "--hud-title", "T", "--own-pid"])
        .arg(std::process::id().to_string())
        .env_clear()
        .env("XDG_RUNTIME_DIR", m.rt.path())
        .env("SWAYSOCK", m.rt.path().join("sway.sock"))
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(p.stderr.take());
    // Has something to say on stderr: there is no clipboard here.
    let mut stdin = p.stdin.take().unwrap();
    writeln!(stdin, "{ACTIVATE}").unwrap();
    assert!(wait_for(T, || p.try_wait().unwrap().is_some()));
    assert_eq!(p.wait().unwrap().code(), Some(0));
    m.all_clean();
}

#[test]
fn a_bad_request_is_never_quoted() {
    let m = MockSway::start("");
    let mut c = m.child();
    for bad in [
        r#"{"id":5,"op":"clip-write","items":"TOPSECRET"}"#,
        r#"{"id":5,"op":"clip-write","items":[{"mime":"image/png","base64":"TOPSECRET!"}]}"#,
        r#"{"id":5,"op":"clip-write","items":[{"mime":"text/plain","text":"TOPSECRET"}]}"#,
        r#"{"id":5,"op":"last-result","text":"TOPSECRET","select":7}"#,
        r#"{"id":5,"op":"last-result","text":"TOPSECRET"}"#,
        r#"{"id":5,"op":"trim-selection","text":"TOPSECRET"}"#,
        r#"{"id":5,"op":"TOPSECRET"}"#,
    ] {
        let r = c.ask(bad);
        assert!(!r.to_string().contains("SECRET"), "{r}");
    }
    c.w.send(r#"{"op":"clip-write" TOPSECRET"#);
    let e = c.until(|v| v["ev"] == "error");
    assert!(!e.to_string().contains("SECRET"), "{e}");
    let said = c.w.stderr_text();
    assert!(!said.contains("SECRET"), "{said}");
}

#[test]
fn release_binds_do_not_pile_up() {
    let m = MockSway::start("");
    let mut c = m.child();
    let mut other = m.child();
    for _ in 0..20 {
        c.set_keys();
        c.swallow(r#""escape","return","tab","page""#);
        assert_eq!(c.ask(DEACTIVATE)["ok"], true);
        assert_eq!(c.ask(ACTIVATE)["ok"], true);
    }
    other.set_keys();
    other.swallow(r#""return""#);
    c.eof();
    other.kill();
    let mut next = m.child();
    next.set_keys();
    next.eof();
    m.all_clean();
    assert_eq!(m.ours().len(), 4);
    assert_eq!(m.state.lock().unwrap().added_releases, 4, "each once");
}

#[test]
fn a_lost_answer_never_adds_a_release_bind_twice() {
    for f in [Fault::Drop, Fault::DropReply] {
        // The message that adds them.
        let m = MockSway::start("");
        let mut c = m.child();
        m.fault(Some(("claude-qw up 105", f)));
        assert_eq!(c.ask(HOLDS)["result"]["bound"], json!([]));
        m.fault(None);
        c.set_keys();
        assert_eq!(m.state.lock().unwrap().added_releases, 4);
        // The look at the mark: carried out unseen it says so until a reload.
        let mut late = m.child();
        m.fault(Some(("claude-quick-write-mark", f)));
        assert_eq!(late.ask(HOLDS)["result"]["bound"], json!([]));
        m.fault(None);
        let r = late.ask(HOLDS);
        if f == Fault::DropReply {
            let why = r["result"]["refused"]["talk"].as_str().unwrap();
            assert!(why.contains("reload"), "{why}");
            m.state.lock().unwrap().binds.clear();
            m.event(0, &json!({"change": "reload"}));
            std::thread::sleep(MS(300));
        }
        late.set_keys();
        assert!(m.ours().contains(&"105^".to_owned()));
        late.eof();
        c.eof();
        m.all_clean();
    }
}

#[test]
fn a_taken_key_never_has_a_release_bind() {
    // It could not be removed, and an input method would not get the release of
    // Enter while it is there.
    let m = MockSway::start("");
    let mut c = m.child();
    for _ in 0..2 {
        c.swallow(r#""escape","return","ctrl-return","tab","page""#);
        assert_eq!(m.ours().len(), 6);
        assert_eq!(c.ask(r#"{"id":3,"op":"swallow-off"}"#)["ok"], true);
        assert!(m.ours().is_empty(), "{:?}", m.ours());
    }
    // Every press counts, also when the key's end was never seen.
    c.swallow(r#""return""#);
    for _ in 0..2 {
        m.bind_runs("nop claude-qw sd return");
        c.lines(&["return true", "return false"]);
    }
    c.eof();
    m.all_clean();
}

#[test]
fn a_reload_with_two_children_binds_again() {
    let m = MockSway::start("");
    let mut kids = [m.child(), m.child()];
    for c in &mut kids {
        c.set_keys();
        c.swallow(r#""escape""#);
    }
    let before = m.ours();
    m.state.lock().unwrap().binds.clear();
    m.event(0, &json!({"change": "reload"}));
    let ok = wait_for(T, || m.ours() == before);
    assert!(ok, "{before:?} -> {:?}", m.ours());
    let [a, b] = &mut kids;
    a.eof();
    std::thread::sleep(MS(1500));
    assert_eq!(m.ours(), before, "the other one still needs them");
    b.eof();
    m.all_clean();
}

#[test]
fn lost_unbinds_at_the_exit() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    c.swallow(r#""escape","return","tab""#);
    m.fault(Some(("unbind", Fault::Drop)));
    c.eof();
    assert!(!m.presses().is_empty());
    assert_eq!(m.records().len(), 1, "the record outlives them");
    m.fault(None);
    m.all_clean();
}

#[test]
fn a_held_lock_at_the_exit() {
    let m = MockSway::start("").short_limits();
    let mut c = m.child();
    c.swallow(r#""escape","return""#);
    let lock = std::fs::File::open(m.instance().unwrap().join(".lock")).unwrap();
    lock.lock().unwrap();
    c.eof();
    assert_eq!(m.records().len(), 1);
    std::thread::sleep(MS(600));
    drop(lock);
    m.all_clean();
}

/// Another profile is busy with the keys for longer than anybody waits.
#[test]
fn keys_refused_for_a_busy_lock_come_later() {
    let m = MockSway::start("").short_limits();
    let mut c = m.child();
    let lock = std::fs::File::open(m.instance().unwrap().join(".lock")).unwrap();
    lock.lock().unwrap();
    let r = c.ask(r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"off"}"#);
    let why = r["result"]["refused"]["dictate"].as_str().unwrap();
    assert!(why.contains("busy"), "{r}");
    drop(lock);
    let v = c.until(|v| v["ev"] == "caps");
    assert_eq!(v["keys"]["bound"], json!(["dictate"]), "{v}");
    c.eof();
    m.all_clean();
}

#[test]
fn a_lost_swallow_off_is_an_error_and_is_done_later() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.swallow(r#""return""#);
    m.fault(Some(("unbind", Fault::Drop)));
    let r = c.ask(r#"{"id":3,"op":"swallow-off"}"#);
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(m.presses(), ["Return"]);
    m.fault(None);
    assert!(wait_for(T, || m.presses().is_empty()));
}

#[test]
fn an_add_without_an_answer_counts_as_there() {
    let m = MockSway::start("");
    let mut c = m.child();
    m.fault(Some(("claude-qw sd return", Fault::DropReply)));
    assert_eq!(c.swallow(r#""return""#)["ok"], false);
    assert_eq!(m.presses(), ["Return"], "sway did it all the same");
    m.fault(None);
    assert_eq!(c.ask(r#"{"id":3,"op":"swallow-off"}"#)["ok"], true);
    assert!(m.presses().is_empty());
    c.eof();
    m.all_clean();
}

#[test]
fn no_hold_without_a_working_watch() {
    let m = MockSway::start("").short_limits();
    let mut c = m.child();
    c.set_keys();
    for f in [Fault::Refuse, Fault::Drop, Fault::Slow(MS(300))] {
        m.fault(Some((
            "bindcode --input-device=1:1:kbd --no-repeat --inhibited Ctrl+9 ",
            f,
        )));
        m.press("105");
        let e = c.until(|v| v["ev"] == "error");
        assert!(e["msg"].as_str().unwrap().contains("ignored"), "{e}");
        assert!(c.key_lines(MS(700)).is_empty());
        m.release("105");
        m.fault(None);
        std::thread::sleep(MS(200));
    }
    assert!(wait_for(T, || m.state.lock().unwrap().watching() == 0));
    m.press("105");
    c.lines(&["dictate true"]);
}

#[test]
fn a_bind_of_the_user_ends_a_hold() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    m.press("105");
    c.until(|v| v["ev"] == "hold");
    m.bind_runs("exec something");
    c.lines(&["stray null", "dictate false"]);
}

#[test]
fn a_tap_during_a_slow_request_is_no_hold() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    m.press("105");
    std::thread::sleep(MS(50));
    m.fault(Some(("Escape", Fault::Slow(MS(700)))));
    c.w.send(r#"{"id":2,"op":"swallow","keys":["escape"]}"#);
    std::thread::sleep(MS(50));
    m.release("105");
    assert!(c.key_lines(MS(1500)).is_empty());
}

#[test]
fn swallowed_keys_reach_only_who_asked() {
    let m = MockSway::start("");
    let mut kids = [m.child(), m.child()];
    kids[0].swallow(r#""escape""#);
    m.bind_runs("nop claude-qw sd escape");
    kids[0].lines(&["escape true", "escape false"]);
    assert!(kids[1].key_lines(MS(300)).is_empty());
}

#[test]
fn a_killed_process_leaves_nothing_taken() {
    let m = MockSway::start("");
    let mut a = m.child();
    let mut b = m.child();
    b.set_keys();
    a.set_keys();
    a.swallow(r#""escape","return","tab""#);
    let of_b = {
        let mut v = m.ours();
        v.retain(|c| c.starts_with(|c: char| c.is_ascii_digit()) || c.contains('+'));
        v
    };
    a.kill();
    let t = Instant::now();
    assert!(wait_for(T, || m.presses().iter().all(|c| of_b.contains(c))));
    assert!(t.elapsed() < MS(1500), "Enter works again at once");
    // The guard is done.
    std::thread::sleep(MS(1500));
    assert_eq!(m.ours(), of_b);
    b.eof();
    m.inert(&["105^", "62^", "Ctrl+62^", "Shift+105^"]);
}

#[test]
fn killed_during_a_hold() {
    // The guard, another profile and the next start must all leave the release
    // bind alone that sway points at.
    for guard_too in [false, true] {
        let m = MockSway::start("");
        let mut other = m.child();
        let mut a = m.child();
        a.set_keys();
        m.press("105");
        a.until(|v| v["ev"] == "hold");
        if guard_too {
            // SAFETY: the guard of our own child.
            unsafe { libc::kill(m.guard_of(a.w.child.id()) as libc::pid_t, libc::SIGKILL) };
        }
        a.kill();
        let ok = wait_for(MS(9000), || {
            m.presses().is_empty() && m.state.lock().unwrap().watching() == 0
        });
        assert!(ok, "left: {:?}", m.ours());
        // Longer than the guard's wait and the others' cleanup.
        std::thread::sleep(MS(7000));
        other.eof();
        let mut next = m.child();
        next.set_keys();
        assert!(m.ours().contains(&"105^".to_owned()));
        assert!(!m.state.lock().unwrap().use_after_free, "sway crashes");
        // The next one uses the bind that is still there.
        m.release("105");
        m.press("105");
        next.lines(&["dictate true"]);
        m.release("105");
        next.lines(&["dictate false"]);
        next.eof();
        m.inert(&["105^", "62^", "Ctrl+62^", "Shift+105^"]);
    }
}

#[test]
fn a_dead_guard_is_replaced() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.swallow(r#""return""#);
    let first = m.guard_of(c.w.child.id());
    // SAFETY: the guard of our own child.
    unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };
    assert!(wait_for(T, || m.guard_of(c.w.child.id()) != first));
    c.kill();
    assert!(wait_for(T, || m.presses().is_empty()), "by the new one");
}

#[test]
fn keys_go_back_when_the_app_stops_asking() {
    let m = MockSway::start("");
    let mut c = m.child();
    assert_eq!(c.swallow(r#""escape","return""#)["ok"], true);
    std::thread::sleep(MS(10_000));
    assert_eq!(c.swallow(r#""escape","return""#)["ok"], true);
    std::thread::sleep(MS(25_000));
    assert_eq!(m.presses(), ["Escape", "Return"], "asked for again");
    assert!(wait_for(MS(8000), || m.presses().is_empty()));
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("apps get them"), "{e}");
    // It can have them again.
    assert_eq!(c.swallow(r#""escape""#)["ok"], true);
    assert_eq!(m.presses(), ["Escape"]);
    c.eof();
    m.all_clean();
}

/// Every request that is refused before `activate`.
const NEEDS_ACTIVE: [&str; 12] = [
    HOLDS,
    r#"{"id":1,"op":"swallow","keys":["escape"]}"#,
    r#"{"id":1,"op":"swallow-off"}"#,
    r#"{"id":1,"op":"hud","action":"prepare"}"#,
    r#"{"id":1,"op":"focus","target":"hud"}"#,
    r#"{"id":1,"op":"paste","hwnd":1}"#,
    r#"{"id":1,"op":"clip-read"}"#,
    r#"{"id":1,"op":"clip-clear"}"#,
    r#"{"id":1,"op":"clip-write","items":[{"mime":"text/plain","text":"x"}]}"#,
    r#"{"id":1,"op":"read-window","hwnd":1}"#,
    r#"{"id":1,"op":"last-result","text":"x"}"#,
    r#"{"id":1,"op":"setup-run","step":"x"}"#,
];

#[test]
fn a_passive_child_changes_nothing() {
    let m = MockSway::start("seat * keyboard_grouping none\n");
    // Even a question to the accessibility bus can change something there.
    let bus = UnixListener::bind(m.rt.path().join("bus")).unwrap();
    bus.set_nonblocking(true).unwrap();
    let mut c = Child { w: m.spawn() };
    let ready = c.until(|v| v["ev"] == "ready");
    assert_eq!(ready["caps"]["setup"][0]["id"], "sway-keyboard-grouping");
    for req in NEEDS_ACTIVE {
        let r = c.ask(req);
        assert_eq!(r["ok"], false, "{req}");
        assert!(r["error"].as_str().unwrap().contains("activate"), "{r}");
    }
    assert_eq!(
        c.ask(r#"{"id":2,"op":"probe"}"#)["result"]["verdict"],
        "no_window"
    );
    m.state.lock().unwrap().config.clear();
    let r = c.ask(r#"{"id":3,"op":"recheck"}"#);
    assert_eq!(r["result"]["caps"]["setup"], json!([]), "looked again");
    assert_eq!(
        r["result"]["keys"],
        json!({"bound": [], "detail": {}, "refused": {}})
    );
    assert_eq!(c.ask(DEACTIVATE)["ok"], true);
    std::thread::sleep(MS(1500));
    assert!(bus.accept().is_err(), "D-Bus was used");
    assert_eq!(c.ask(ACTIVATE)["ok"], true);
    assert!(
        wait_for(T, || bus.accept().is_ok()),
        "this test would see it"
    );
    c.kill();
    let m = MockSway::start("");
    let mut c = Child { w: m.spawn() };
    c.until(|v| v["ev"] == "ready");
    c.eof();
    assert_eq!(m.state.lock().unwrap().commands, 0);
    assert!(m.instance().is_none(), "no record");
}

#[test]
fn deactivate_and_activate_again() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    c.swallow(r#""escape""#);
    m.press("105");
    c.until(|v| v["ev"] == "hold");
    assert_eq!(c.ask(DEACTIVATE)["ok"], true);
    assert!(m.presses().is_empty(), "at once");
    assert_eq!(c.ask(HOLDS)["ok"], false);
    // While the old guard still waits for the key, and then after it.
    assert_eq!(c.ask(ACTIVATE)["ok"], true);
    c.set_keys();
    let all = m.ours();
    m.release("105");
    std::thread::sleep(MS(1800));
    assert_eq!(m.ours(), all, "the old guard leaves the new binds alone");
    m.press("105");
    c.lines(&["dictate true"]);
    m.release("105");
    c.until(|v| v["ev"] == "hold");
    assert_eq!(c.ask(DEACTIVATE)["ok"], true);
    m.all_clean();
    assert!(c.w.child.try_wait().unwrap().is_none(), "still there");
    c.eof();
}

#[test]
fn a_closed_stdout_is_a_clean_end() {
    use std::process::{Command, Stdio};
    let m = MockSway::start("");
    let mut p = Command::new(common::BIN)
        .args(["quick-write", "--hud-title", "T", "--unknown", "--own-pid"])
        .arg(std::process::id().to_string())
        .env_clear()
        .env("XDG_RUNTIME_DIR", m.rt.path())
        .env("SWAYSOCK", m.rt.path().join("sway.sock"))
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = p.stdin.take().unwrap();
    writeln!(stdin, "{ACTIVATE}\n{HOLDS}").unwrap();
    assert!(wait_for(T, || !m.presses().is_empty()));
    drop(p.stderr.take());
    drop(p.stdout.take());
    // The next line has nobody to go to.
    writeln!(stdin, "{ACTIVATE}").unwrap();
    let ended = wait_for(T, || p.try_wait().unwrap().is_some());
    assert!(ended);
    assert_eq!(p.wait().unwrap().code(), Some(0));
    m.all_clean();
}

#[test]
fn an_app_that_is_gone_during_the_start() {
    let m = MockSway::start("");
    m.state.lock().unwrap().slow_config = MS(1400);
    let mut w = m.spawn();
    w.close_stdin();
    let t = Instant::now();
    assert!(w.wait(T).success());
    assert!(t.elapsed() < MS(900), "{:?}", t.elapsed());
    assert!(w.next(MS(50)).is_none());
}

#[test]
fn a_reload_after_a_kill_binds_everything_again() {
    let m = MockSway::start("");
    let mut a = m.child();
    a.set_keys();
    let before = m.ours();
    a.kill();
    m.inert(&["105^", "62^", "Ctrl+62^", "Shift+105^"]);
    // Nobody is there to see it.
    m.state.lock().unwrap().binds.clear();
    let mut b = m.child();
    b.set_keys();
    assert_eq!(m.ours(), before, "release binds too");
    b.eof();
    m.all_clean();
}

#[test]
fn a_failed_reload_is_done_later() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    let before = m.ours();
    m.state.lock().unwrap().binds.clear();
    m.fault(Some(("bindcode", Fault::Drop)));
    m.event(0, &json!({"change": "reload"}));
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("is off"), "{e}");
    m.fault(None);
    assert!(wait_for(T, || m.ours() == before), "{:?}", m.ours());
    m.press("105");
    c.lines(&["dictate true"]);
}

/// A program called like a locker; nothing on this machine is locked.
fn lock(m: &MockSway) -> std::process::Child {
    let fake = m.rt.path().join("waylock");
    std::fs::copy("/usr/bin/sleep", &fake).unwrap();
    std::process::Command::new(&fake)
        .arg("30")
        .env("SWAYSOCK", m.rt.path().join("sway.sock"))
        .spawn()
        .unwrap()
}

#[test]
fn a_lock_without_a_hold() {
    // sway does not tell: it is looked for while Quick write is in use, which
    // goes on after the key is up (the text is cleaned up, a card is shown).
    const SHOW: &str = r#"{"id":3,"op":"hud","action":"show"}"#;
    const HIDE: &str = r#"{"id":3,"op":"hud","action":"hide"}"#;
    const OFF: &str = r#"{"id":2,"op":"swallow-off"}"#;
    for (begin, end) in [
        (r#"{"id":2,"op":"swallow","keys":["escape"]}"#, OFF),
        (SHOW, HIDE),
    ] {
        let m = MockSway::start("");
        let mut c = m.child();
        let locked = |v: &Value| v["ev"] == "locked";
        let mut locker = lock(&m);
        let idle = Instant::now() + MS(4000);
        while let Some(v) = c.w.next(idle.saturating_duration_since(Instant::now())) {
            assert!(!locked(&v), "nobody asked while nothing goes on: {v}");
        }
        assert_eq!(c.ask(begin)["ok"], true);
        assert_eq!(c.until(locked)["locked"], true, "{begin}");
        // Its end is news also when nothing goes on any more.
        c.ask(end);
        locker.kill().unwrap();
        locker.wait().unwrap();
        assert_eq!(c.until(locked)["locked"], false, "{begin}");
        c.eof();
    }
}

#[test]
fn a_lock_ends_a_hold() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    m.press("105");
    c.until(|v| v["ev"] == "hold");
    let mut locker = lock(&m);
    let v = c.until(|v| v["ev"] == "hold");
    assert_eq!(v["down"], false);
    assert_eq!(c.until(|v| v["ev"] == "locked")["locked"], true);
    locker.kill().unwrap();
    locker.wait().unwrap();
    assert_eq!(c.until(|v| v["ev"] == "locked")["locked"], false);
}

#[test]
fn guard_killed_too() {
    // Then a running process does it, or the next one that starts.
    for with_other in [true, false] {
        let m = MockSway::start("");
        let other = with_other.then(|| m.child());
        let mut a = m.child();
        a.set_keys();
        a.swallow(r#""return""#);
        let guard = m.guard_of(a.w.child.id());
        // SAFETY: the guard of our own child.
        unsafe { libc::kill(guard as libc::pid_t, libc::SIGKILL) };
        a.kill();
        std::thread::sleep(MS(300));
        assert!(!m.presses().is_empty());
        let next = (!with_other).then(|| m.child());
        assert!(wait_for(MS(8000), || m.presses().is_empty()));
        drop((other, next));
    }
}

/// Whoever cleans up after a profile that was killed together with its guard keeps
/// its own keys.
#[test]
fn cleaning_up_after_another_profile() {
    let m = MockSway::start("");
    let (mut a, mut b) = (m.child(), m.profile("com.anthropic.Claude-b"));
    for c in [&mut a, &mut b] {
        c.ask(r#"{"id":1,"op":"set-keys","dictate":"right-control","talk":"off","card":"f8"}"#);
        c.swallow(r#""return""#);
    }
    a.swallow(r#""return","tab""#);
    let guard = m.guard_of(a.w.child.id());
    // SAFETY: the guard of our own child.
    unsafe { libc::kill(guard as libc::pid_t, libc::SIGKILL) };
    a.kill();
    assert!(wait_for(MS(8000), || m.records().len() == 1), "cleaned up");
    let mut left = m.presses();
    left.sort();
    assert_eq!(left, ["105", "74", "74", "Return"]);
    m.press("105");
    b.until(|v| v["ev"] == "hold");
    m.release("105");
    b.eof();
    m.all_clean();
}

#[test]
fn a_dead_record_does_not_cost_the_user_a_bind() {
    let m = MockSway::start("");
    let mut a = m.child();
    a.swallow(r#""tab""#);
    let guard = m.guard_of(a.w.child.id());
    // SAFETY: as above.
    unsafe { libc::kill(guard as libc::pid_t, libc::SIGKILL) };
    a.kill();
    // The user reloads with a bind sway cannot tell from ours.
    {
        let mut st = m.state.lock().unwrap();
        st.binds.clear();
        st.config = "bindsym --inhibited Tab exec user\n".into();
        assert!(st.command("bindsym --inhibited Tab exec user"));
    }
    let mut c = m.child();
    // Nor does asking for the key.
    let r = c.swallow(r#""tab","escape""#);
    assert_eq!(r["ok"], true);
    assert!(!m.presses().contains(&"Tab".to_owned()));
    c.eof();
    let st = m.state.lock().unwrap();
    assert!(st.binds.values().any(|r| r == "exec user"));
}

#[test]
fn a_plain_bind_of_the_user_is_told() {
    let m = MockSway::start("bindsym Return exec term\nbindsym Page_Up exec up\n");
    let mut c = m.child();
    c.w.send(r#"{"id":2,"op":"swallow","keys":["return","page"]}"#);
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("Return"), "{e}");
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("Prior"), "{e}");
    assert_eq!(m.presses(), ["Next"]);
}

#[test]
fn keyboard_grouping_none_is_a_step_for_the_user() {
    let m = MockSway::start("seat * keyboard_grouping none\n");
    let mut c = m.child();
    let r = c.ask(HOLDS);
    assert_eq!(r["result"]["bound"], json!([]));
    let why = r["result"]["refused"]["dictate"].as_str().unwrap();
    assert!(why.contains("keyboard_grouping"), "{why}");
    let open = c.ask(r#"{"id":5,"op":"recheck"}"#);
    let step = &open["result"]["caps"]["setup"];
    assert_eq!(step.as_array().unwrap().len(), 1);
    assert_eq!(step[0]["id"], "sway-keyboard-grouping");
    assert_eq!(step[0]["run"], false);
    assert_eq!(step[0]["for"], json!(["keys"]));
    assert!(step[0].get("command").is_none());
    // Refused, whether the step is known or not, and with fresh caps.
    for (req, why) in [
        (
            r#"{"id":7,"op":"setup-run","step":"sway-keyboard-grouping"}"#,
            "cannot do this step",
        ),
        (
            r#"{"id":8,"op":"setup-run","step":"x","command":"reboot"}"#,
            "not open",
        ),
        (r#"{"id":9,"op":"setup-run"}"#, "not open"),
    ] {
        let r = c.ask(req);
        assert_eq!(r["result"]["done"], false, "{r}");
        assert!(
            r["result"]["message"].as_str().unwrap().contains(why),
            "{r}"
        );
        assert_eq!(&r["result"]["caps"]["setup"], step);
    }
    c.w.send(r#"{"id":"sway-keyboard-grouping","op":"setup-run"}"#);
    let r = c.until(|v| v["id"] == "sway-keyboard-grouping");
    assert!(
        r["result"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot do"),
        "{r}"
    );
    m.state.lock().unwrap().config.clear();
    let done = c.ask(r#"{"id":6,"op":"recheck"}"#);
    assert_eq!(done["result"]["caps"]["setup"], json!([]));
    assert_eq!(done["result"]["keys"]["bound"], json!(["dictate", "talk"]));
    m.press("105");
    c.lines(&["dictate true"]);
}

#[test]
fn unavailable_line() {
    let rt = TempDir::new("q");
    let me = std::process::id().to_string();
    let mut w = Watcher::spawn_args(
        &[
            "quick-write",
            "--own-pid",
            &me,
            "--hud-title",
            "T",
            "--from-the-future",
            "x",
        ],
        &[
            ("XDG_RUNTIME_DIR", &rt.path().display().to_string()),
            ("NIRI_SOCKET", "/nonexistent"),
        ],
    );
    let v = w.expect(T);
    assert_eq!(v["ev"], "unavailable");
    assert!(v["reason"].as_str().unwrap().contains("niri"), "{v}");
    assert!(w.wait(T).success());
    assert!(w.stderr_text().contains("--from-the-future"));
}

#[test]
fn a_function_key_as_hold_key() {
    let m = MockSway::start("bindsym F9 exec user\n");
    let mut c = m.child();
    let r = c.ask(r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"left-control","card":"f9"}"#);
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["dictate", "talk"]), "{r}");
    let why =
        "F9 is already used by your sway configuration (config, line 1: bindsym F9 exec user)";
    assert_eq!(r["refused"], json!({ "card": why }));
    assert_eq!(
        r["detail"],
        json!({
            "dictate": {"cost": "taken"},
            "talk": {"cost": "shared"},
            "card": {"code": "owned", "owner": "sway: config, line 1: bindsym F9 exec user"},
        })
    );
    // Twice for F8: reported by its keyboard, and taken from applications.
    let binds = |combo: &str| {
        let st = m.state.lock().unwrap();
        let of = st.binds.iter().filter(|(k, _)| k.2 == combo);
        of.map(|(_, run)| run.clone()).collect::<Vec<_>>()
    };
    let both = |all: Vec<String>| {
        ["take 74", "down 74", "up 74"]
            .iter()
            .all(|t| all.iter().any(|run| run.ends_with(t)))
    };
    assert!(both(binds("74")), "{:?}", binds("74"));
    assert_eq!(binds("37").len(), 2);
    m.bind_runs("nop claude-qw take 74");
    m.press("74");
    c.lines(&["dictate true"]);
    m.release("74");
    c.lines(&["dictate false"]);
    // A letter, without a modifier.
    m.press("74");
    c.lines(&["dictate true"]);
    assert_eq!(binds("54"), ["nop claude-qw stray"]);
    m.bind_runs("nop claude-qw stray");
    c.lines(&["stray null", "dictate false"]);
    // Another hold key.
    m.press("74");
    c.until(|v| v["ev"] == "hold");
    m.press("37");
    c.lines(&["stray null", "dictate false"]);
    // A kill gives F8 back to the applications.
    c.kill();
    m.all_clean();
    m.inert(&["37^", "74^"]);
}

/// The user gives a hold key up, or takes one, and reloads.
#[test]
fn a_reload_changes_whose_key_it_is() {
    let m = MockSway::start("bindsym F9 exec user\n");
    let mut c = m.child();
    let keys = r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"f9","card":"nope"}"#;
    assert_eq!(c.ask(keys)["result"]["bound"], json!(["dictate"]));
    let reload = |config: &str| {
        {
            let mut st = m.state.lock().unwrap();
            st.binds.clear();
            st.config = config.into();
        }
        m.event(0, &json!({"change": "reload"}));
    };
    reload("");
    let v = c.until(|v| v["ev"] == "caps");
    assert_eq!(v["keys"]["bound"], json!(["dictate", "talk"]), "{v}");
    let card = &v["keys"]["detail"]["card"];
    assert_eq!(card, &json!({"code": "unsupported"}), "never asked for");
    m.press("75");
    assert_eq!(c.until(|v| v["ev"] == "hold")["key"], "talk");
    m.release("75");
    c.until(|v| v["ev"] == "hold");
    reload("bindsym F8 exec user\n");
    let v = c.until(|v| v["ev"] == "caps");
    assert_eq!(v["keys"]["bound"], json!(["talk"]), "{v}");
    assert_eq!(v["keys"]["detail"]["dictate"]["code"], "owned");
}

#[test]
fn keys_that_are_none() {
    let m = MockSway::start("");
    let mut c = m.child();
    let r = c.ask(r#"{"id":1,"op":"set-keys","dictate":"ctrl+alt+d","talk":"nope","card":"f13"}"#);
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["card"]));
    let d = &r["detail"];
    assert_eq!(
        (&d["dictate"]["code"], &d["talk"]["code"]),
        (&json!("unsupported"), &json!("unsupported"))
    );
    assert_eq!(r["refused"]["talk"], "unknown key \"nope\"");
    let r = c.ask(r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"f8","card":"off"}"#);
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["dictate"]));
    assert_eq!(r["refused"], json!({"talk": "the same key as dictate"}));
    assert_eq!(r["detail"]["talk"], json!({"code": "same-key"}));
    c.eof();
}

#[test]
fn keys_are_free_while_one_is_recorded() {
    let on = r#"{"id":5,"op":"pause-keys","on":true}"#;
    let off = r#"{"id":5,"op":"pause-keys","on":false}"#;
    let m = MockSway::start("");
    let mut c = m.passive();
    assert_eq!(
        c.ask(on),
        json!({"id": 5, "ok": true, "result": {}}),
        "nothing is bound"
    );
    c.ask(ACTIVATE);
    c.set_keys();
    c.swallow(r#""escape""#);
    let before = m.presses();
    // It ends a running hold.
    m.press("105");
    c.lines(&["dictate true"]);
    c.w.send(on);
    c.lines(&["dictate false"]);
    let free = || m.presses().is_empty() && m.state.lock().unwrap().watching() == 0;
    assert!(wait_for(T, free), "{:?}", m.presses());
    m.release("105");
    // The app goes on asking for the keys of its card, and looks at the caps.
    c.swallow(r#""escape","tab""#);
    let keys = c.ask(r#"{"id":4,"op":"recheck"}"#)["result"]["keys"].clone();
    assert_eq!(
        keys["bound"],
        json!(["dictate", "talk"]),
        "what counts again soon"
    );
    m.event(0, &json!({"change": "reload"}));
    std::thread::sleep(MS(300));
    assert!(m.presses().is_empty());
    assert_eq!(c.ask(off)["result"], json!({}));
    let mut want = before.clone();
    want.push("Tab".into());
    assert_eq!(m.presses(), want);
    m.press("105");
    c.lines(&["dictate true"]);
    m.release("105");
    c.until(|v| v["ev"] == "hold");
    // New keys end it as well.
    c.ask(on);
    c.ask(r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"off"}"#);
    assert_eq!(m.presses(), ["74", "74", "Escape", "Tab"]);
    // And the end of the process.
    c.ask(on);
    c.eof();
    m.all_clean();
}

/// Takes a minute.
#[test]
fn a_recording_nobody_ends() {
    let m = MockSway::start("");
    let mut c = m.child();
    c.set_keys();
    c.ask(r#"{"id":5,"op":"pause-keys","on":true}"#);
    std::thread::sleep(Duration::from_secs(58));
    assert!(m.presses().is_empty());
    assert!(wait_for(T, || m.presses().len() == 4));
}
