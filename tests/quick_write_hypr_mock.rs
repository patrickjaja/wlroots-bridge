//! `quick-write` against a mock Hyprland, with a Lua configuration and with an
//! `hyprland.conf`: reloads, kills, lost replies, two profiles, the lock. The
//! mock reads requests the way Hyprland does (1023 bytes at a time, blocking)
//! and keeps binds and rules; of Lua it understands what we send.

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
const MS: fn(u64) -> Duration = Duration::from_millis;
const HOLDS: &str = r#"{"id":1,"op":"set-keys","talk":"right-control+right-shift","card":"off","dictate":"right-control"}"#;
const PREPARE: &str = r#"{"id":2,"op":"hud","action":"prepare"}"#;

const ACTIVATE: &str = r#"{"id":99,"op":"activate"}"#;
const DEACTIVATE: &str = r#"{"id":98,"op":"deactivate"}"#;

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Close the connection instead of doing it.
    Drop,
    /// Do it, then close the connection.
    DropReply,
    Slow(Duration),
}

#[derive(Debug, Clone, PartialEq)]
struct Bind {
    mask: u32,
    /// `code:105`, `mouse:272` or a name.
    key: String,
    release: bool,
    on: bool,
    name: String,
    event: String,
    /// Of the user's.
    submap: &'static str,
}

#[derive(Default)]
struct State {
    conf: bool,
    version: String,
    keyboard: String,
    extra_keyboard: &'static str,
    locked: bool,
    binds: Vec<Bind>,
    /// Window rule -> enabled.
    rules: BTreeMap<String, bool>,
    fault: Option<(&'static str, Fault)>,
    /// A request had no end: the desktop stood still.
    froze: bool,
    lengths: Vec<usize>,
    /// Namespace of a layer surface on the screen.
    layer: &'static str,
    /// Answers for `j/clients` and `j/activewindow`: one window has the focus.
    window: bool,
    /// Lists binds without their flags.
    lazy: bool,
    /// `P.on` and `P.want` of the Lua side, by process.
    held: BTreeSet<String>,
    want: BTreeMap<String, Vec<bool>>,
    /// Requests that change something.
    changes: usize,
    /// How many binds the user has.
    users: usize,
}

const MODS: [&str; 8] = [
    "SHIFT", "CAPS", "CTRL", "ALT", "MOD2", "MOD3", "SUPER", "MOD5",
];

fn mask(mods: &str) -> u32 {
    let bit = |m: &str| MODS.iter().position(|x| *x == m).map_or(0, |i| 1 << i);
    mods.split([' ', '+']).map(bit).sum()
}

/// The text between `a` and the next `b`.
fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let from = s.find(a)? + a.len();
    s[from..].split(b).next()
}

/// Description of the press bind of a key that is no modifier (Lua).
const PRESS_NAME: &str = "claude-qw-key";

impl Bind {
    fn owner(&self) -> &str {
        match self.event.split_once(' ') {
            Some((name, _)) if self.name == PRESS_NAME => name,
            _ => &self.name,
        }
    }

    /// Taken with any modifiers.
    fn is_held(&self) -> bool {
        self.event.contains(" sh ")
    }
}

impl State {
    /// What the press and release handlers do inside Hyprland.
    fn switch_held(&mut self) {
        if self.conf {
            return;
        }
        for (name, want) in &self.want {
            let held = self.held.contains(name);
            let of = |b: &&mut Bind| b.name == *name && b.is_held();
            for (b, want) in self.binds.iter_mut().filter(of).zip(want) {
                b.on = held && *want;
            }
        }
    }

    fn add(&mut self, combo: &str, release: bool, on: bool, name: &str, event: &str) {
        let (mods, key) = combo
            .rsplit_once(" + ")
            .or(combo.rsplit_once(", "))
            .unwrap_or(("", combo));
        self.binds.push(Bind {
            mask: mask(mods),
            key: key.trim().to_owned(),
            release,
            on,
            name: name.to_owned(),
            event: event.to_owned(),
            submap: "",
        });
    }

    /// `submap = resize` with `bind = , <key>, ...` in it.
    fn users_submap(&mut self, key: &str) {
        self.add(key, false, true, "user", "x");
        self.binds.last_mut().unwrap().submap = "resize";
        self.users += 1;
    }

    /// `remove()` for binds of one process. 0.56 erases every bind with the same
    /// modifiers and key name, and a `code:` bind has no name.
    fn drop_of(&mut self, name: &str, by_code: Option<bool>) {
        let old = self.version.starts_with("0.56");
        let all = std::mem::take(&mut self.binds);
        let (gone, stay): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|b| b.owner() == name && by_code.is_none_or(|c| c == b.key.contains(':')));
        let (keys, gone): (Vec<_>, Vec<_>) = gone.into_iter().partition(|b| b.name == PRESS_NAME);
        let named = |b: &Bind| Some(b.key.clone()).filter(|k| !k.starts_with("code:"));
        let same = |g: &Bind, b: &Bind| g.mask == b.mask && named(g) == named(b);
        self.binds = stay;
        if old {
            self.binds.retain(|b| !gone.iter().any(|g| same(g, b)));
            // Only switched off.
            self.binds
                .extend(keys.into_iter().map(|b| Bind { on: false, ..b }));
        }
    }

    /// One `keyword ...` of an `hyprland.conf` session.
    fn keyword(&mut self, k: &str) -> String {
        if let Some(rest) = k.strip_prefix("windowrule[") {
            // `keyword` ends the name at the first space.
            let (name, value) = rest.split_once(' ').unwrap();
            let Some((name, field)) = name.split_once("]:") else {
                return "Invalid".into();
            };
            let on = self.rules.entry(name.to_owned()).or_insert(true);
            if field == "enable" {
                *on = value == "true";
            }
        } else if let Some(rest) = k.strip_prefix("unbind ") {
            let (mods, key) = rest.split_once(", ").unwrap();
            let mask = mask(mods);
            self.binds.retain(|b| !(b.mask == mask && b.key == key));
        } else if let Some(rest) = k.strip_prefix("bind") {
            let (flags, rest) = rest.split_once(' ').unwrap();
            let mut f: Vec<&str> = rest.split(", ").collect();
            if flags.contains('k') {
                let known = |k: &str| k == self.keyboard || k == self.extra_keyboard;
                assert!(f.remove(2).split(' ').all(known), "{k}");
            }
            let [mods, key, name, "event", event] = f[..] else {
                return "Invalid dispatcher".into();
            };
            let combo = format!("{mods}, {key}");
            self.add(&combo, flags.contains('r'), true, name, event);
        } else {
            return "unknown".into();
        }
        "ok".into()
    }

    /// The Lua that `quick-write` sends.
    fn eval(&mut self, s: &str) -> String {
        let pid = between(s, "G.p[\"", "\"]").unwrap_or("").to_owned();
        let name = format!("claude-qw-{pid}");
        if s.contains(&format!("G.p[\"{pid}\"] = nil")) && !pid.is_empty() {
            self.drop_of(&name, None);
        } else if s.contains("P.hold = {}") {
            self.drop_of(&name, Some(true));
            let codes = |n: usize| {
                let list = s.split("ipairs({").nth(n)?.split("})").next()?;
                Some(
                    list.split(", ")
                        .filter(|c| !c.is_empty())
                        .collect::<Vec<_>>(),
                )
            };
            if let (Some(shared), Some(taken)) = (codes(1), codes(2)) {
                assert!(s.contains(&format!("{:?}", self.keyboard)));
                let tag = between(s, "hl.bind(\"", "\"").unwrap().to_owned();
                assert!(s.contains("{auto_consuming = true, "));
                assert!(
                    s.contains("elseif tostring(e.bind)"),
                    "never removed on 0.56"
                );
                for c in shared.iter().chain(&taken) {
                    for (up, what) in [(false, "down"), (true, "up")] {
                        let event = format!("{name} {what} {c}");
                        if up || shared.contains(c) {
                            self.add(&format!("{tag}code:{c}"), up, true, &name, &event);
                            continue;
                        }
                        let key = format!("code:{c}");
                        self.binds
                            .retain(|b| b.name != PRESS_NAME || b.key != key || b.on);
                        self.add(&key, false, true, PRESS_NAME, &event);
                    }
                }
                let other = tag.replacen("SHIFT + ", "", 1);
                for c in &taken {
                    self.add(&format!("{other}code:{c}"), false, false, &name, "stray");
                }
                let none = format!("{name} none");
                self.add(&format!("{tag}code:8"), false, true, &name, &none);
                self.add(&format!("{tag}mouse:272"), false, false, &name, "stray");
            }
        } else if s.contains("P.down = {}") {
            self.drop_of(&name, Some(false));
            for l in s.lines().filter(|l| l.contains("= hl.bind(")) {
                let combo = between(l, "hl.bind(\"", "\"").unwrap();
                let event = between(l, "event(\"", "\"").unwrap();
                self.add(combo, l.starts_with("P.up"), false, &name, event);
            }
        } else if let Some(on) = between(s, "local on = {", "}") {
            let on: Vec<bool> = on.split(", ").map(|b| b == "true").collect();
            let mine = |b: &&mut Bind| b.name == name && !b.key.contains(':');
            if !self.binds.iter_mut().any(|b| mine(&b)) {
                return "error: bind is gone".into();
            }
            let up =
                s.contains("else b:set_enabled(true)") || s.contains("then b:set_enabled(true)");
            let mut downs = on.into_iter();
            for b in self.binds.iter_mut().filter(mine).filter(|b| !b.is_held()) {
                b.on = if b.release { up } else { downs.next().unwrap() };
            }
            let want = between(s, "P.want = {", "}").unwrap();
            let want = want.split(", ").map(|b| b == "true").collect();
            self.want.insert(name, want);
            self.switch_held();
        } else if s.contains("hl.window_rule(") {
            let key = between(s, "local K = \"", "\"").unwrap();
            self.rules.insert(format!("{key}-place"), true);
            self.rules.insert(format!("{key}-passive"), true);
        } else if let Some(key) = between(s, "G.r[\"", "\"]") {
            let on = s.contains("r:set_enabled(true)");
            for (k, v) in &mut self.rules {
                if k.starts_with(key) && (s.contains("if true") || k.ends_with("-passive")) {
                    *v = on;
                }
            }
        }
        "ok".into()
    }

    fn reply(&mut self, req: &str) -> String {
        let old = self.conf;
        match req {
            "j/status" => {
                json!({"configProvider": if old { "hyprlang" } else { "lua" }}).to_string()
            }
            "j/version" => json!({"version": self.version}).to_string(),
            "j/devices" => {
                let mut all = vec![json!({"name": self.keyboard})];
                if !self.extra_keyboard.is_empty() {
                    all.push(json!({"name": self.extra_keyboard}));
                }
                json!({"keyboards": all}).to_string()
            }
            "j/locked" => json!({"locked": self.locked}).to_string(),
            "j/clients" if self.window => json!([{
                "address": "0x5", "stableId": "18000005", "mapped": true, "at": [0, 0],
                "size": [9, 9], "monitor": 0, "class": "foot", "title": "t", "pid": 9
            }])
            .to_string(),
            "j/activewindow" if self.window => r#"{"address":"0x5"}"#.into(),
            "j/layers" => {
                json!({"A": {"levels": {"3": [{"namespace": self.layer, "w": 5}]}}}).to_string()
            }
            "j/clients" | "j/monitors" => "[]".into(),
            "j/cursorpos" => r#"{"x":1,"y":1}"#.into(),
            "[[BATCH]]binds;j/locked" => {
                let binds: String = self.binds.iter().map(|b| self.show(b)).collect();
                format!("{binds}\n\n\n{{\n    \"locked\": {}\n}}\n\n\n", self.locked)
            }
            r if r.starts_with("j/") => "{}".into(),
            r if r.starts_with("[[BATCH]]") => {
                assert!(old);
                let one = |c: &str| {
                    let k = c.strip_prefix("keyword ").expect(c);
                    format!("{}\n\n\n", self.keyword(k))
                };
                r["[[BATCH]]".len()..].split(';').map(one).collect()
            }
            r if r.starts_with("keyword ") => self.keyword(&r["keyword ".len()..]),
            r if r.starts_with("eval ") => self.eval(r),
            _ => "ok".into(),
        }
    }

    fn show(&self, b: &Bind) -> String {
        let code = b.key.strip_prefix("code:").filter(|_| self.conf);
        let key = if code.is_some() { "" } else { &b.key };
        let taken = b.mask == 0 && b.key.contains(':');
        let letters = match (
            b.release,
            b.event.starts_with("claude") && b.key.contains(':'),
        ) {
            (true, true) => "lrnd",
            (false, true) if taken => "d",
            (false, true) => "nd",
            (true, false) => "rd",
            (false, false) => "d",
        };
        format!(
            "bind{}\n\tmodmask: {}\n\tsubmap: {}\n\tkey: {key}\n\tkeycode: {}\n\tdescription: {}\n\n",
            if self.lazy {
                letters.replace('n', "")
            } else {
                letters.to_owned()
            },
            b.mask,
            b.submap,
            code.unwrap_or("0"),
            b.name
        )
    }
}

fn read_request(c: &mut UnixStream, froze: &mut bool) -> String {
    let mut all = Vec::new();
    let mut buf = [0u8; 1023];
    c.set_read_timeout(Some(MS(1500))).unwrap();
    loop {
        match c.read(&mut buf) {
            Ok(n) => {
                all.extend_from_slice(&buf[..n]);
                if n < buf.len() {
                    break;
                }
            }
            Err(_) => {
                *froze = true;
                break;
            }
        }
    }
    String::from_utf8(all).unwrap()
}

struct Mock {
    rt: TempDir,
    state: Arc<Mutex<State>>,
    subs: Arc<Mutex<Vec<UnixStream>>>,
}

impl Mock {
    fn start(conf: bool) -> Self {
        Self::version(conf, "0.56.2")
    }

    fn version(conf: bool, version: &str) -> Self {
        let rt = TempDir::new("h");
        let dir = rt.path().join("hypr/sig_1_2");
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = State {
            conf,
            version: version.into(),
            keyboard: "kbd".into(),
            ..State::default()
        };
        // The user's own binds: same keys, never ours to remove.
        st.add("Escape", false, true, "user", "x");
        st.add("SUPER + code:105", false, true, "user", "x");
        // Told apart from ours only by its code, which 0.56 forgets.
        st.add("code:172", false, true, "user", "x");
        st.users = 3;
        let state = Arc::new(Mutex::new(st));
        let subs = Arc::new(Mutex::new(Vec::new()));
        let (l, l2) = (
            UnixListener::bind(dir.join(".socket.sock")).unwrap(),
            UnixListener::bind(dir.join(".socket2.sock")).unwrap(),
        );
        let (st, su) = (state.clone(), subs.clone());
        // One request at a time, as in the compositor's main loop.
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut froze = false;
                let req = read_request(&mut c, &mut froze);
                let slow = st.lock().unwrap().fault;
                if let Some((t, Fault::Slow(d))) = slow
                    && req.contains(t)
                {
                    std::thread::sleep(d);
                }
                let mut st = st.lock().unwrap();
                st.froze |= froze;
                st.lengths.push(req.len());
                let looks = req.starts_with("j/") || req == "[[BATCH]]binds;j/locked";
                st.changes += usize::from(!looks);
                let fault = st.fault.filter(|(t, _)| req.contains(t)).map(|(_, f)| f);
                if fault == Some(Fault::Drop) {
                    continue;
                }
                let reply = st.reply(&req);
                if fault != Some(Fault::DropReply) {
                    let _ = c.write_all(reply.as_bytes());
                }
            }
        });
        std::thread::spawn(move || {
            for c in l2.incoming().flatten() {
                su.lock().unwrap().push(c);
            }
        });
        Self { rt, state, subs }
    }

    fn child(&self) -> Child {
        let mut c = self.passive();
        c.ok(ACTIVATE);
        c
    }

    /// Started, not activated.
    fn passive(&self) -> Child {
        self.start_as("com.anthropic.Claude")
    }

    fn start_as(&self, app_id: &str) -> Child {
        let me = std::process::id().to_string();
        let w = Watcher::spawn_args(
            &[
                "quick-write",
                "--own-pid",
                &me,
                "--hud-title",
                "T",
                "--app-id",
                app_id,
            ],
            &[
                ("XDG_RUNTIME_DIR", &self.rt.path().display().to_string()),
                ("HYPRLAND_INSTANCE_SIGNATURE", "sig_1_2"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent"),
                ("WLROOTS_BRIDGE_TEST_QW_PATIENT", "1"),
            ],
        );
        let c = Child { w };
        assert_eq!(c.until(|v| v["ev"] == "ready")["desktop"], "hyprland");
        c
    }

    fn event(&self, line: &str) {
        for c in self.subs.lock().unwrap().iter_mut() {
            let _ = c.write_all(format!("{line}\n").as_bytes());
        }
    }

    /// Run every bind of ours for a key code.
    fn key(&self, code: u8, down: bool) {
        let key = format!("code:{code}");
        let run: Vec<String> = {
            let st = self.state.lock().unwrap();
            let hit = |b: &&Bind| b.on && b.key == key && b.release != down && b.name != "user";
            st.binds
                .iter()
                .filter(hit)
                .map(|b| b.event.clone())
                .collect()
        };
        if code != 54 {
            let mut st = self.state.lock().unwrap();
            for e in &run {
                let (name, what) = e.split_once(' ').unwrap();
                if what.starts_with("down") {
                    st.held.insert(name.to_owned());
                } else if what.starts_with("up") {
                    st.held.remove(name);
                }
            }
            st.switch_held();
        }
        for e in run {
            self.event(&format!("custom>>{e}"));
        }
    }

    /// Press and release a named key while `mods` are down. Does the
    /// application get it?
    fn tap(&self, name: &str, mods: u32) -> bool {
        let run = |release: bool| -> Vec<String> {
            let st = self.state.lock().unwrap();
            let any = |b: &Bind| b.mask.count_ones() > 3;
            st.binds
                .iter()
                .filter(|b| b.on && b.release == release && b.name != "user")
                .filter(|b| b.key.eq_ignore_ascii_case(name))
                .filter(|b| any(b) || b.mask == mods)
                .map(|b| b.event.clone())
                .collect()
        };
        let down = run(false);
        for e in down.iter().chain(&run(true)) {
            self.event(&format!("custom>>{e}"));
        }
        down.is_empty()
    }

    fn reload(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.binds.retain(|b| b.name == "user");
            st.held.clear();
            st.want.clear();
            st.rules.clear();
        }
        self.event("configreloaded>>");
    }

    /// Hold keys and enabled swallow presses of a process, as key names.
    fn of(&self, c: &Child) -> BTreeSet<String> {
        let name = format!("claude-qw-{}", c.w.child.id());
        let st = self.state.lock().unwrap();
        let hold =
            |b: &&Bind| b.owner() == name && b.on && !b.event.ends_with("stray") && !b.is_held();
        st.binds
            .iter()
            .filter(hold)
            .filter(|b| b.release == b.key.contains("code:"))
            .map(|b| b.key.to_lowercase())
            .collect()
    }

    fn rules(&self) -> (bool, bool) {
        let st = self.state.lock().unwrap();
        let on = |passive: bool| {
            st.rules
                .iter()
                .any(|(k, v)| *v && k.contains("-passive") == passive)
        };
        (on(false), on(true))
    }

    fn fault(&self, f: Option<(&'static str, Fault)>) {
        self.state.lock().unwrap().fault = f;
    }

    fn records(&self) -> usize {
        let base = self.rt.path().join("claude-quick-write/hyprland");
        let dirs = std::fs::read_dir(base).into_iter().flatten().flatten();
        let files = dirs.flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten());
        files
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    }

    fn guard_of(&self, c: &Child) -> libc::pid_t {
        let pid = c.w.child.id();
        let f: PathBuf = std::fs::read_dir(self.rt.path().join("claude-quick-write/hyprland"))
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path()
            .join(format!("{pid}.json"));
        let v: Value = serde_json::from_slice(&std::fs::read(f).unwrap()).unwrap();
        v["guard"]["pid"].as_i64().unwrap() as libc::pid_t
    }

    fn all_clean(&self) {
        let left = || {
            let st = self.state.lock().unwrap();
            let is_left = |b: &&Bind| b.name != "user" && (b.on || b.name != PRESS_NAME);
            st.binds.iter().filter(is_left).count()
        };
        assert!(wait_for(T, || left() == 0), "{} binds left", left());
        assert!(wait_for(T, || self.rules() == (false, false)));
        let st = self.state.lock().unwrap();
        let users = st.binds.iter().filter(|b| b.name == "user").count();
        assert_eq!(users, st.users, "the user's binds");
        assert!(!st.froze, "the desktop stood still");
    }
}

struct Child {
    w: Watcher,
}

fn key_line(v: &Value) -> Option<String> {
    if v["ev"] == "hold" {
        return Some(format!("{} {}", v["key"].as_str().unwrap(), v["down"]));
    }
    (v["ev"] == "stray").then(|| "stray".into())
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

    fn ok(&mut self, line: &str) -> Value {
        let r = self.ask(line);
        assert_eq!(r["ok"], true, "{r}");
        r["result"].clone()
    }

    fn set_keys(&mut self) {
        assert_eq!(self.ok(HOLDS)["bound"], json!(["dictate", "talk"]));
    }

    fn swallow(&mut self, keys: &str) -> Value {
        self.ask(&format!(r#"{{"id":3,"op":"swallow","keys":[{keys}]}}"#))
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
        got.extend(self.hold_lines(MS(30)));
        let said = self.w.stderr_text();
        assert_eq!(got, want, "{others:?} stderr:\n{said}");
    }

    fn hold_lines(&self, d: Duration) -> Vec<String> {
        let end = Instant::now() + d;
        let mut out = Vec::new();
        while let Some(v) = self.w.next(end.saturating_duration_since(Instant::now())) {
            out.extend(key_line(&v));
        }
        out
    }

    fn eof(&mut self) {
        self.w.close_stdin();
        assert!(self.w.wait(T).success());
    }

    fn kill(&mut self) {
        self.w.child.kill().unwrap();
        self.w.child.wait().unwrap();
    }
}

fn set(keys: &[&str]) -> BTreeSet<String> {
    keys.iter().map(|k| (*k).to_owned()).collect()
}

fn kill_guard(pid: libc::pid_t) {
    // SAFETY: the guard of our own child.
    unsafe { libc::kill(pid, libc::SIGKILL) };
}

/// Both configuration formats.
fn both(test: impl Fn(&Mock)) {
    for conf in [false, true] {
        test(&Mock::start(conf));
    }
}

#[test]
fn a_passive_child_changes_nothing() {
    both(|m| {
        let mut c = m.passive();
        for req in [HOLDS, PREPARE, r#"{"id":1,"op":"swallow","keys":["tab"]}"#] {
            assert_eq!(c.ask(req)["ok"], false);
        }
        c.ok(r#"{"id":3,"op":"recheck"}"#);
        c.ok(r#"{"id":3,"op":"probe"}"#);
        c.ok(DEACTIVATE);
        c.eof();
        assert_eq!(m.state.lock().unwrap().changes, 0);
        assert!(!m.rt.path().join("claude-quick-write").exists());
    });
}

#[test]
fn deactivate_and_activate_again() {
    both(|m| {
        let mut c = m.child();
        for _ in 0..2 {
            c.set_keys();
            c.ok(PREPARE);
            c.swallow(r#""escape""#);
            m.key(105, true);
            c.until(|v| v["ev"] == "hold");
            c.ok(DEACTIVATE);
            m.all_clean();
            assert_eq!(c.ask(HOLDS)["ok"], false);
            c.ok(ACTIVATE);
        }
        // The guards of the earlier rounds do not touch this one.
        c.set_keys();
        std::thread::sleep(MS(700));
        assert_eq!(m.of(&c), set(&["code:105", "code:62"]));
        c.kill();
        m.all_clean();
    });
}

#[test]
fn holds_strays_and_a_clean_exit() {
    both(|m| {
        let mut c = m.child();
        c.set_keys();
        c.ok(PREPARE);
        assert_eq!(m.rules(), (true, true));
        assert_eq!(c.swallow(r#""escape","ctrl-return""#)["ok"], true);
        assert_eq!(m.of(&c), set(&["code:105", "code:62", "escape", "return"]));
        m.key(105, true);
        c.lines(&["dictate true"]);
        m.event(&format!("custom>>claude-qw-{} stray", c.w.child.id()));
        c.lines(&["stray"]);
        m.key(105, false);
        c.lines(&["dictate false"]);
        let watching = || {
            let st = m.state.lock().unwrap();
            let on = |b: &&Bind| b.on && b.event.ends_with(" stray");
            st.binds.iter().filter(on).count()
        };
        assert!(wait_for(T, || watching() == 0));
        c.ok(r#"{"id":4,"op":"swallow-off"}"#);
        assert_eq!(m.of(&c), set(&["code:105", "code:62"]));
        c.eof();
        m.all_clean();
    });
}

#[test]
fn hyprland_conf_watches_every_other_key_during_a_hold() {
    let m = Mock::start(true);
    let mut c = m.child();
    c.set_keys();
    m.key(105, true);
    c.until(|v| v["ev"] == "hold");
    m.key(54, true);
    c.lines(&["stray"]);
    m.key(105, false);
    c.lines(&["dictate false"]);
    m.fault(Some(("stray", Fault::Drop)));
    m.key(105, true);
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("ignored"), "{e}");
    assert!(c.hold_lines(MS(600)).is_empty(), "no hold without a watch");
}

#[test]
fn a_key_without_a_symbol_is_no_hold() {
    both(|m| {
        let mut c = m.child();
        c.set_keys();
        let me = c.w.child.id();
        // What 0.56 with Lua does for such a key.
        for e in ["down 62", "down 105", "none"] {
            m.event(&format!("custom>>claude-qw-{me} {e}"));
        }
        assert!(c.hold_lines(MS(700)).is_empty());
        m.key(105, false);
        m.key(105, true);
        c.lines(&["dictate true"]);
    });
}

#[test]
fn a_reload_brings_everything_back() {
    both(|m| {
        let mut c = m.child();
        c.set_keys();
        c.ok(PREPARE);
        c.swallow(r#""return""#);
        let before = m.of(&c);
        m.key(105, true);
        c.until(|v| v["ev"] == "hold");
        m.reload();
        c.lines(&["dictate false"]);
        assert!(wait_for(T, || m.of(&c) == before && m.rules() == (true, true)));
        // And when Hyprland does not answer at that moment.
        m.fault(Some(("a", Fault::Drop)));
        m.reload();
        c.until(|v| v["ev"] == "error");
        std::thread::sleep(MS(500));
        m.fault(None);
        assert!(wait_for(T, || m.of(&c) == before && m.rules() == (true, true)));
        m.key(105, true);
        c.lines(&["dictate true"]);
        c.eof();
        m.all_clean();
    });
}

#[test]
fn a_kill_during_a_hold_leaves_nothing() {
    both(|m| {
        for guard_too in [false, true] {
            let other = m.child();
            let mut c = m.child();
            c.set_keys();
            c.swallow(r#""escape","return","tab""#);
            m.key(105, true);
            c.until(|v| v["ev"] == "hold");
            if guard_too {
                kill_guard(m.guard_of(&c));
            }
            c.kill();
            assert!(wait_for(MS(9000), || m.of(&c).is_empty()));
            m.key(105, false);
            drop(other);
            m.all_clean();
        }
    });
}

#[test]
fn keys_go_back_when_the_app_stops_asking() {
    std::thread::scope(|s| {
        for conf in [false, true] {
            s.spawn(move || {
                let m = Mock::start(conf);
                let mut c = m.child();
                c.swallow(r#""escape","return""#);
                std::thread::sleep(MS(28_000));
                assert_eq!(m.of(&c), set(&["escape", "return"]));
                assert!(wait_for(MS(8000), || m.of(&c).is_empty()));
                let e = c.until(|v| v["ev"] == "error");
                assert!(e["msg"].as_str().unwrap().contains("apps get them"), "{e}");
                c.eof();
                m.all_clean();
            });
        }
    });
}

#[test]
fn a_failed_watch_does_not_cost_the_next_one() {
    let m = Mock::start(true);
    let mut c = m.child();
    c.set_keys();
    m.fault(Some(("BATCH", Fault::Drop)));
    m.key(105, true);
    let e = c.until(|v| v["ev"] == "error");
    assert!(e["msg"].as_str().unwrap().contains("ignored"), "{e}");
    m.fault(None);
    m.key(105, false);
    m.key(105, true);
    c.until(|v| v["ev"] == "hold");
    m.key(54, true);
    c.lines(&["stray"]);
    m.key(105, false);
    // One of several requests did not get through; `tick` clears the rest.
    m.fault(Some(("code:200,", Fault::DropReply)));
    m.key(105, true);
    c.until(|v| v["ev"] == "error");
    m.fault(None);
    m.key(105, false);
    let strays = || {
        let st = m.state.lock().unwrap();
        st.binds
            .iter()
            .filter(|b| b.event.ends_with("stray"))
            .count()
    };
    assert!(wait_for(T, || strays() == 0), "{} left", strays());
}

#[test]
fn a_hyprland_that_binds_another_way_is_refused() {
    both(|m| {
        m.state.lock().unwrap().lazy = true;
        let mut c = m.child();
        let r = c.ok(HOLDS);
        assert_eq!(r["bound"], json!([]));
        let why = r["refused"]["dictate"].as_str().unwrap();
        assert!(why.contains("another way"), "{why}");
        assert!(m.of(&c).is_empty(), "and nothing stays");
    });
}

#[test]
fn keys_that_are_not_there_are_told_in_the_caps() {
    both(|m| {
        m.state.lock().unwrap().lazy = true;
        let mut c = m.passive();
        assert_eq!(c.ok(ACTIVATE)["caps"]["keys"], "modifier");
        c.w.send(HOLDS);
        let caps = c.until(|v| v["ev"] == "caps")["caps"].clone();
        assert_eq!(caps["keys"], "none");
        let note = caps["notes"][0].as_str().unwrap();
        assert!(note.contains("does not work here"), "{note}");
        c.until(|v| v["id"] == 1);
        assert_eq!(c.ok(r#"{"id":4,"op":"recheck"}"#)["caps"], caps);
        // A reload with everything in order: said without being asked.
        m.state.lock().unwrap().lazy = false;
        m.reload();
        let caps = c.until(|v| v["ev"] == "caps")["caps"].clone();
        assert_eq!(caps["keys"], "modifier");
        assert!(!caps["notes"].to_string().contains("does not work here"));
        c.set_keys();
        c.eof();
        m.all_clean();
    });
}

#[test]
fn a_key_that_was_refused_once_can_be_bound_again() {
    const OFF: &str = r#"{"id":5,"op":"set-keys","talk":"off","card":"off","dictate":"off"}"#;
    const RECHECK: &str = r#"{"id":4,"op":"recheck"}"#;
    let lazy = |m: &Mock, on: bool| m.state.lock().unwrap().lazy = on;
    let caps = |c: &Child| c.until(|v| v["ev"] == "caps")["caps"]["keys"].clone();
    both(|m| {
        let mut c = m.child();
        lazy(m, true);
        c.w.send(HOLDS);
        assert_eq!(caps(&c), "none");
        lazy(m, false);
        // What the app does on `none`; then it offers its keys again.
        c.w.send(OFF);
        assert_eq!(caps(&c), "modifier");
        c.set_keys();
        // The same with a look, and with a reload while no key is wanted.
        lazy(m, true);
        m.state.lock().unwrap().keyboard = "kbd-c".into();
        c.w.send(HOLDS);
        assert_eq!(caps(&c), "none");
        lazy(m, false);
        let r = c.ok(RECHECK);
        assert_eq!(r["caps"]["keys"], "modifier");
        assert_eq!(r["keys"]["bound"], json!(["dictate", "talk"]));
        // A Hyprland that never takes them: the app is not sent in circles.
        lazy(m, true);
        m.state.lock().unwrap().keyboard = "kbd-d".into();
        c.ok(OFF);
        for n in 1..=3 {
            c.w.send(HOLDS);
            assert_eq!(caps(&c), "none");
            c.w.send(OFF);
            if n < 3 {
                assert_eq!(caps(&c), "modifier");
            }
        }
        while let Some(v) = c.w.next(MS(300)) {
            assert_ne!(v["ev"], "caps", "{v}");
        }
        lazy(m, false);
        m.reload();
        assert_eq!(caps(&c), "modifier");
        c.set_keys();
        c.eof();
        m.all_clean();
    });
}

#[test]
fn a_taken_key_is_taken_from_a_hold_too() {
    const CTRL: u32 = 4;
    both(|m| {
        let taken = |c: &Child| -> Vec<String> {
            let mut out = Vec::new();
            while let Some(v) = c.w.next(MS(250)) {
                if v["ev"] == "swallowed" {
                    out.push(format!("{} {}", v["vk"].as_str().unwrap(), v["down"]));
                }
            }
            out
        };
        let mut c = m.child();
        c.set_keys();
        m.key(105, true);
        c.until(|v| v["ev"] == "hold");
        // Asked for during the hold, as the app does.
        assert!(m.tap("escape", CTRL), "not taken yet");
        assert_eq!(c.swallow(r#""escape""#)["ok"], true);
        assert!(!m.tap("escape", CTRL), "the app gets no Ctrl+Escape");
        assert_eq!(taken(&c), ["escape true", "escape false"], "once");
        assert!(m.tap("tab", CTRL), "not asked for");
        m.key(105, false);
        assert!(wait_for(T, || m.tap("escape", CTRL)), "the user's again");
        taken(&c);

        // Asked for before it. Ctrl+Return is a key of its own until the Ctrl
        // is a hold.
        c.swallow(r#""escape","return","ctrl-return","tab""#);
        assert!(!m.tap("return", CTRL));
        assert_eq!(taken(&c), ["ctrl-return true", "ctrl-return false"]);
        for (hold, vk) in [(false, "ctrl-return"), (true, "return")] {
            m.key(105, true);
            if hold {
                c.until(|v| v["ev"] == "hold");
            } else {
                assert!(wait_for(MS(300), || {
                    let st = m.state.lock().unwrap();
                    st.binds.iter().any(|b| b.is_held() && b.on)
                }));
            }
            assert!(!m.tap("return", CTRL));
            m.key(105, false);
            assert_eq!(taken(&c), [format!("{vk} true"), format!("{vk} false")]);
        }
        c.eof();
        m.all_clean();
    });
}

#[test]
fn each_profile_brings_back_its_own_after_a_reload() {
    both(|m| {
        let names = ["com.anthropic.Claude", "com.anthropic.Claude-work"];
        let mut kids = names.map(|n| m.start_as(n));
        for c in &mut kids {
            c.ok(ACTIVATE);
            c.ok(PREPARE);
        }
        let mut quiet = m.start_as("com.anthropic.Claude-quiet");
        quiet.ok(ACTIVATE);
        let [a, b] = &mut kids;
        a.set_keys();
        a.swallow(r#""escape""#);
        b.swallow(r#""tab""#);
        let rules = || m.state.lock().unwrap().rules.clone();
        let before = (m.of(a), m.of(b), rules());
        assert_eq!(before.2.len(), 4, "two for each card: {:?}", before.2);
        m.reload();
        let now = || (m.of(a), m.of(b), rules());
        assert!(wait_for(T, || now() == before), "{:?}", now());
        std::thread::sleep(MS(1200));
        assert_eq!(now(), before);
        assert!(m.of(&quiet).is_empty());
        // The end of one leaves the other's.
        a.eof();
        assert!(wait_for(T, || m.of(a).is_empty()));
        assert_eq!(m.of(b), before.1);
        assert_eq!(rules().values().filter(|on| **on).count(), 2);
        b.eof();
        quiet.eof();
        m.all_clean();
    });
}

#[test]
fn a_symbol_less_key_in_a_hold_cancels_it() {
    let m = Mock::start(false);
    let mut c = m.child();
    c.set_keys();
    m.key(105, true);
    c.until(|v| v["ev"] == "hold");
    let me = c.w.child.id();
    for e in ["down 105", "down 62", "none", "stray"] {
        m.event(&format!("custom>>claude-qw-{me} {e}"));
    }
    c.lines(&["stray"]);
    m.key(105, false);
    c.lines(&["dictate false"]);
}

#[test]
fn a_keyboard_with_a_name_that_cannot_be_bound() {
    let m = Mock::start(true);
    m.state.lock().unwrap().extra_keyboard = "odd[2],name";
    let mut c = m.child();
    c.w.send(HOLDS);
    let e = c.until(|v| v["ev"] == "error");
    let msg = e["msg"].as_str().unwrap();
    assert!(msg.contains("left out") && !msg.contains("odd"), "{e}");
    c.set_keys();
    while let Some(v) = c.w.next(MS(300)) {
        assert_ne!(v["ev"], "error", "said once: {v}");
    }
}

#[test]
fn nothing_is_pasted_under_a_launcher() {
    both(|m| {
        {
            let mut st = m.state.lock().unwrap();
            st.window = true;
            st.layer = "launcher";
        }
        let mut c = m.child();
        let paste = r#"{"id":5,"op":"paste","hwnd":402653189}"#;
        let r = c.ok(paste);
        assert_eq!(
            r,
            json!({"pasted": false, "reason": "another window is active"})
        );
        let probe = r#"{"id":6,"op":"probe"}"#;
        assert_eq!(c.ok(probe)["verdict"], "no_window");
        m.state.lock().unwrap().layer = "waybar";
        assert_ne!(c.ok(probe)["verdict"], "no_window");
        // Here it gets as far as looking for the (missing) Wayland socket.
        assert_eq!(c.ask(paste)["ok"], false);
    });
}

#[test]
fn a_queued_paste_does_not_outlive_deactivate() {
    let m = Mock::start(false);
    m.state.lock().unwrap().window = true;
    let mut c = m.child();
    m.fault(Some(("j/activewindow", Fault::Slow(MS(500)))));
    c.w.send(r#"{"id":5,"op":"probe"}"#);
    c.w.send(r#"{"id":6,"op":"paste","hwnd":402653189}"#);
    c.w.send(DEACTIVATE);
    let r = c.until(|v| v["id"] == 6);
    assert!(r["error"].as_str().unwrap().contains("not active"), "{r}");
}

#[test]
fn lost_replies() {
    both(|m| {
        let mut c = m.child();
        assert_eq!(c.swallow(r#""return""#)["ok"], true);
        let (off, tab) = if m.state.lock().unwrap().conf {
            ("unbind", "sd tab")
        } else {
            ("local on", "local on")
        };
        m.fault(Some((off, Fault::Drop)));
        let r = c.ask(r#"{"id":4,"op":"swallow-off"}"#);
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(m.of(&c), set(&["return"]), "still taken, and the app knows");
        m.fault(None);
        assert!(wait_for(T, || m.of(&c).is_empty()), "done later");
        // Done, but the answer got lost.
        m.fault(Some((tab, Fault::DropReply)));
        assert_eq!(c.swallow(r#""tab""#)["ok"], false);
        m.fault(None);
        assert_eq!(c.ask(r#"{"id":4,"op":"swallow-off"}"#)["ok"], true);
        assert!(m.of(&c).is_empty());
        c.eof();
        m.all_clean();
    });
}

#[test]
fn two_profiles_with_the_same_card() {
    both(|m| {
        let (mut a, mut b) = (m.child(), m.child());
        for c in [&mut a, &mut b] {
            c.set_keys();
            c.ok(PREPARE);
            c.swallow(r#""escape""#);
        }
        let masks: BTreeSet<u32> = {
            let st = m.state.lock().unwrap();
            let ours = st.binds.iter().filter(|b| b.name != "user");
            ours.filter(|b| b.key == "code:105")
                .map(|b| b.mask)
                .collect()
        };
        assert_eq!(masks.len(), 2, "each its own tag");
        let of_b = m.of(&b);
        a.kill();
        assert!(wait_for(T, || m.of(&a).is_empty()));
        std::thread::sleep(MS(500));
        assert_eq!(m.of(&b), of_b);
        assert_eq!(m.rules(), (true, true), "b's card still needs them");
        let mut a = m.child();
        a.ok(PREPARE);
        a.eof();
        std::thread::sleep(MS(500));
        assert_eq!(m.rules(), (true, true));
        b.eof();
        m.all_clean();
    });
}

#[test]
fn hyprland_tells_a_lock_at_any_time() {
    both(|m| {
        let c = m.child();
        m.state.lock().unwrap().locked = true;
        // Nothing is held, taken or shown.
        assert_eq!(c.until(|v| v["locked"] == true)["ev"], "locked");
    });
}

#[test]
fn a_lock_ends_a_hold() {
    both(|m| {
        let mut c = m.child();
        c.set_keys();
        m.key(105, true);
        c.until(|v| v["ev"] == "hold");
        m.state.lock().unwrap().locked = true;
        let v = c.until(|v| v["ev"] == "hold");
        assert_eq!(v["down"], false);
        assert_eq!(c.until(|v| v["ev"] == "locked")["locked"], true);
        m.state.lock().unwrap().locked = false;
        assert_eq!(c.until(|v| v["ev"] == "locked")["locked"], false);
    });
}

#[test]
fn unreadable_binds_refuse_every_key() {
    both(|m| {
        let mut c = m.child();
        m.fault(Some(("]binds", Fault::Drop)));
        let r = c.ok(HOLDS);
        assert_eq!(r["bound"], json!([]));
        let why = r["refused"]["talk"].as_str().unwrap();
        assert!(why.contains("could not be read"), "{why}");
    });
}

#[test]
fn no_request_length_stops_the_desktop() {
    let m = Mock::start(false);
    let mut c = m.child();
    let mut longest = |name: String, talk: &str| {
        {
            let mut st = m.state.lock().unwrap();
            st.keyboard = name;
            st.lengths.clear();
        }
        c.ok(&format!(
            r#"{{"id":1,"op":"set-keys","talk":"{talk}","card":"off","dictate":"right-control"}}"#
        ));
        *m.state.lock().unwrap().lengths.iter().max().unwrap()
    };
    // The name is in the request several times, so its length alone does not
    // reach every multiple.
    let (n, talk) = ["off", "f8", "right-shift"]
        .into_iter()
        .find_map(|talk| {
            let one = longest("k".into(), talk);
            let step = longest("kk".into(), talk) - one;
            let n = (1..1023).find(|n| (one + step * n) % 1023 == 0)?;
            Some((n, talk))
        })
        .unwrap();
    assert_eq!(longest("k".repeat(n + 1), talk) % 1023, 0);
    assert!(!m.state.lock().unwrap().froze);
}

#[test]
fn versions_and_formats() {
    for (conf, version, ok) in [
        (false, "0.57.2", true),
        (true, "0.56.3", true),
        (true, "0.55.4", false),
        (false, "0.58.0", false),
    ] {
        let m = Mock::version(conf, version);
        let me = std::process::id().to_string();
        let w = Watcher::spawn_args(
            &["quick-write", "--own-pid", &me, "--hud-title", "T"],
            &[
                ("XDG_RUNTIME_DIR", &m.rt.path().display().to_string()),
                ("HYPRLAND_INSTANCE_SIGNATURE", "sig_1_2"),
            ],
        );
        let v = w.expect(T);
        assert_eq!(v["ev"] == "ready", ok, "{v}");
        if !ok {
            let why = v["reason"].as_str().unwrap();
            for part in [version, "0.56.2", "0.57.2", "hyprland.conf"] {
                assert!(why.contains(part), "{why}");
            }
        }
    }
}

#[test]
fn a_function_key_as_hold_key() {
    const F8: &str =
        r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"left-control","card":"right-shift"}"#;
    for conf in [false, true] {
        let m = Mock::start(conf);
        m.state.lock().unwrap().add("F9", false, true, "user", "x");
        let mut c = m.child();
        let r = c.ok(F8);
        assert_eq!(r["bound"], json!(["dictate", "talk", "card"]), "{r}");
        assert_eq!(r["detail"]["dictate"], json!({"cost": "taken"}));
        assert_eq!(r["detail"]["talk"], json!({"cost": "shared"}));
        let ours = |key: &str| -> Vec<(u32, bool)> {
            let st = m.state.lock().unwrap();
            let of = st
                .binds
                .iter()
                .filter(|b| b.key == key && b.name != "user" && b.on);
            of.map(|b| (b.mask, b.release)).collect()
        };
        assert_eq!(ours("code:74"), [(0, false), (255, true)], "conf {conf}");
        m.key(74, true);
        let down = c.until(|v| v["ev"] == "hold");
        assert_eq!(
            (&down["key"], &down["down"]),
            (&json!("dictate"), &json!(true))
        );
        m.key(74, false);
        assert_eq!(c.until(|v| v["ev"] == "hold")["down"], false);
        // It is another key during a hold of another one, and free after it.
        m.key(37, true);
        c.until(|v| v["ev"] == "hold");
        if conf {
            assert_eq!(ours("code:74"), [(0, false), (255, true), (254, false)]);
        }
        m.key(37, false);
        c.until(|v| v["ev"] == "hold");
        assert!(wait_for(T, || ours("code:74").len() == 2));
        // Pause.
        c.ok(r#"{"id":5,"op":"pause-keys","on":true}"#);
        assert!(ours("code:74").is_empty() && ours("code:37").is_empty());
        c.ok(r#"{"id":5,"op":"pause-keys","on":false}"#);
        assert_eq!(ours("code:74").len(), 2);
        let r = c.ok(r#"{"id":1,"op":"set-keys","dictate":"f9","talk":"off","card":"off"}"#);
        assert_eq!(
            r["detail"]["dictate"],
            json!({"code": "owned", "owner": "Hyprland: \"user\""})
        );
        c.ok(F8);
        c.w.signal("KILL");
        assert!(wait_for(T, || ours("code:74").is_empty()), "its guard");
        let st = m.state.lock().unwrap();
        assert_eq!(st.binds.iter().filter(|b| b.name == "user").count(), 4);
    }
}

/// The press bind of F8 has no modifiers in any process, and Hyprland 0.56 removes
/// binds by modifiers and key, or even without the key.
#[test]
fn one_function_key_in_two_profiles() {
    const F8: &str =
        r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"right-control","card":"off"}"#;
    type Go = fn(&mut Child);
    let ways: [(&str, Go); 5] = [
        ("quit", |c| c.eof()),
        ("kill", |c| c.kill()),
        ("pause", |c| {
            c.ok(r#"{"id":5,"op":"pause-keys","on":true}"#);
        }),
        ("other keys", |c| {
            c.ok(r#"{"id":1,"op":"set-keys","dictate":"f9","talk":"off","card":"off"}"#);
        }),
        ("deactivate", |c| {
            c.ok(DEACTIVATE);
        }),
    ];
    for (conf, version) in [(true, "0.56.2"), (false, "0.56.2"), (false, "0.57.2")] {
        for (name, go) in ways {
            let m = Mock::version(conf, version);
            let (mut a, mut b) = (m.child(), m.start_as("com.anthropic.Claude-b"));
            b.ok(ACTIVATE);
            for c in [&mut a, &mut b] {
                assert_eq!(c.ok(F8)["bound"], json!(["dictate", "talk"]));
            }
            let has = |c: &Child| {
                let name = format!("claude-qw-{}", c.w.child.id());
                let st = m.state.lock().unwrap();
                let of = st.binds.iter().filter(|b| b.owner() == name && b.on);
                let mut all: Vec<_> = of
                    .filter(|b| b.key == "code:74" && !b.event.ends_with("stray"))
                    .map(|b| b.release)
                    .collect();
                all.sort_unstable();
                all
            };
            let ok = [false, true];
            assert_eq!((has(&a), has(&b)), (ok.into(), ok.into()), "both, {conf}");
            go(&mut a);
            assert!(wait_for(T, || has(&a).is_empty()), "{name}");
            assert_eq!(has(&b), ok, "{name}, conf {conf}");
            m.key(74, true);
            assert_eq!(b.until(|v| v["ev"] == "hold")["down"], true);
            m.key(74, false);
            assert_eq!(b.until(|v| v["ev"] == "hold")["down"], false);
            b.eof();
            drop(a);
            m.all_clean();
        }
    }
}

/// `unbind` does not look at the submap, and neither does `remove()` on 0.56.
#[test]
fn a_bind_of_the_user_in_a_submap() {
    const F8: &str = r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"off"}"#;
    const OFF: &str = r#"{"id":1,"op":"set-keys","dictate":"off","talk":"off","card":"off"}"#;
    for (conf, version) in [(true, "0.56.2"), (false, "0.56.2"), (false, "0.57.2")] {
        let m = Mock::version(conf, version);
        m.state.lock().unwrap().users_submap("code:74");
        let mut c = m.child();
        let r = c.ok(F8);
        if conf {
            assert_eq!(r["bound"], json!([]), "{r}");
            let why = r["refused"]["dictate"].as_str().unwrap();
            assert!(
                why.starts_with("F8 is already used by your Hyprland"),
                "{why}"
            );
            assert!(why.contains("in the submap \"resize\""), "{why}");
            assert_eq!(r["detail"]["dictate"]["code"], "owned", "{r}");
        } else {
            assert_eq!(r["bound"], json!(["dictate"]), "{r}");
        }
        c.ok(OFF);
        c.eof();
        m.all_clean();
    }
    // One that comes later, with `hyprctl keyword`: ours stays, and goes with
    // the next reload or once theirs is gone.
    for go in [Child::eof, Child::kill] {
        let m = Mock::start(true);
        let mut c = m.child();
        assert_eq!(c.ok(F8)["bound"], json!(["dictate"]));
        m.state.lock().unwrap().users_submap("code:74");
        assert_eq!(c.ok(F8)["bound"], json!([]));
        go(&mut c);
        let left = || {
            let st = m.state.lock().unwrap();
            let ours = st.binds.iter().filter(|b| b.name != "user").count();
            let theirs = st.binds.iter().filter(|b| b.name == "user").count();
            (ours, theirs == st.users)
        };
        assert!(wait_for(T, || left().0 <= 1), "{:?}", left());
        assert!(wait_for(T, || m.records() == 0), "nobody goes on trying");
        assert_eq!(left(), (1, true));
    }
}

/// F8 is bound, and then the user binds it with `hyprctl keyword`: `unbind` would
/// take both, so our press bind stays.
struct Collision {
    m: Mock,
    c: Child,
}

impl Collision {
    fn new(keys: &str) -> Self {
        let m = Mock::start(true);
        let mut c = m.child();
        let r = c.ok(keys);
        assert_eq!(r["refused"], json!({}), "{r}");
        m.state.lock().unwrap().users_submap("code:74");
        Self { m, c }
    }

    /// Our press binds for F8.
    fn presses(&self) -> usize {
        let st = self.m.state.lock().unwrap();
        let ours = |b: &&Bind| b.name != "user" && b.key == "code:74" && !b.release;
        st.binds.iter().filter(ours).filter(|b| b.mask == 0).count()
    }
}

const F8_ONLY: &str = r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"off"}"#;
const F8_AND_CTRL: &str =
    r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"right-control","card":"off"}"#;

#[test]
fn a_key_that_is_no_hold_key_any_more_does_not_count() {
    let recheck = r#"{"id":4,"op":"recheck"}"#;
    let ctrl = r#"{"id":1,"op":"set-keys","dictate":"off","talk":"right-control","card":"off"}"#;
    for (keys, then) in [(F8_AND_CTRL, recheck), (F8_ONLY, ctrl)] {
        let Collision { m, mut c } = Collision::new(keys);
        c.ok(then);
        // The bind that stayed: a press, and no release.
        m.key(74, true);
        m.key(74, false);
        m.key(105, true);
        c.lines(&["talk true"]);
        m.key(105, false);
        c.lines(&["talk false"]);
        c.eof();
    }
}

#[test]
fn a_keyboard_that_comes_after_the_users_bind() {
    let mut x = Collision::new(F8_AND_CTRL);
    x.m.state.lock().unwrap().extra_keyboard = "kbd2";
    let mut most = 0;
    let end = Instant::now() + MS(8000);
    let (mut told, mut lines) = (None, Vec::new());
    while Instant::now() < end {
        most = most.max(x.presses());
        let Some(v) = x.c.w.next(MS(50)) else {
            continue;
        };
        if v["ev"] == "caps" {
            told = Some(v);
        } else if v["ev"] == "error" {
            lines.push(v["msg"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(most, 1, "one, however often it is tried");
    assert_eq!(lines.len(), 1, "said once: {lines:?}");
    assert!(lines[0].starts_with("the dictate key is off: F8 is already"));
    let v = told.expect("the app hears of it");
    assert_eq!(v["caps"]["keys"], "modifier", "{v}");
    assert_eq!(v["keys"]["bound"], json!(["talk"]), "{v}");
    assert_eq!(v["keys"]["detail"]["dictate"]["code"], "owned", "{v}");
    x.m.key(105, true);
    x.c.lines(&["talk true"]);
    x.m.key(105, false);
    x.c.lines(&["talk false"]);
    // Without a word from the app, and more keyboards: still one.
    x.m.state.lock().unwrap().extra_keyboard = "";
    std::thread::sleep(MS(3500));
    assert_eq!(x.presses(), 1);
    x.c.eof();
    assert_eq!(x.presses(), 1);
}
