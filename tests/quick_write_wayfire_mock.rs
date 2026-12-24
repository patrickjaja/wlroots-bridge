//! `quick-write` against a mock Wayfire socket: what is bound when, how the
//! release of a hold key is told from other modifier changes, and that every
//! bind goes with the process. Without a display, so nothing here sees letters
//! or clicks during a hold.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{TempDir, Watcher, wait_for};
use serde_json::{Value, json};

/// Long: a busy machine must not fail a test.
const T: Duration = Duration::from_secs(30);
const MS: fn(u64) -> Duration = Duration::from_millis;
const MODIFIERS: &str = "keyboard-modifier-state-changed";
const METHODS: [&str; 9] = [
    "command/register-binding",
    "command/unregister-binding",
    "window-rules/events/watch",
    "window-rules/list-views",
    "window-rules/list-outputs",
    "window-rules/configure-view",
    "window-rules/focus-view",
    "window-rules/get-focused-view",
    "wm-actions/set-always-on-top",
];

#[derive(Default)]
struct State {
    methods: Vec<&'static str>,
    /// Client, bind.
    binds: BTreeMap<u64, (u64, String)>,
    next: u64,
    subs: Vec<(u64, Vec<String>, UnixStream)>,
    /// Every request that changes a window.
    changes: Vec<(String, Value)>,
    user: Value,
    /// Answer to `watch` for the modifier event.
    old: bool,
    focused: Value,
    api: u64,
}

impl State {
    fn event(&mut self, v: &Value) {
        for (_, names, c) in &mut self.subs {
            if names.iter().any(|n| v["event"] == **n) {
                write_msg(c, v);
            }
        }
    }

    fn runs(&mut self, binding: &str) -> bool {
        let hit = self.binds.iter().find(|(_, (_, b))| b == binding);
        let Some((id, owner)) = hit.map(|(id, (o, _))| (*id, *o)) else {
            return false;
        };
        let ev = json!({"event": "command-binding", "binding-id": id});
        let sub = self.subs.iter_mut().find(|(o, ..)| *o == owner).unwrap();
        write_msg(&mut sub.2, &ev);
        true
    }
}

struct MockWayfire {
    rt: TempDir,
    state: Arc<Mutex<State>>,
}

fn write_msg(c: &mut UnixStream, v: &Value) {
    let b = v.to_string();
    let mut m = (b.len() as u32).to_ne_bytes().to_vec();
    m.extend_from_slice(b.as_bytes());
    let _ = c.write_all(&m);
}

fn read_msg(c: &mut UnixStream) -> Option<Value> {
    let mut head = [0; 4];
    c.read_exact(&mut head).ok()?;
    let mut body = vec![0; u32::from_ne_bytes(head) as usize];
    c.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn view(id: u64, app_id: &str, title: &str, pid: u32) -> Value {
    let at = json!({"x": 10.0, "y": 20.0, "width": 300.0, "height": 100.0});
    json!({"id": id, "pid": pid, "title": title, "app-id": app_id, "geometry": at,
        "base-geometry": at, "output-id": 1, "role": "toplevel", "mapped": true})
}

fn answer(st: &mut State, me: u64, c: &UnixStream, method: &str, data: &Value) -> Value {
    let ok = json!({"result": "ok"});
    match method {
        "list-methods" => json!({"methods": st.methods}),
        m if m.starts_with("command/") || m.starts_with("wm-") || m.contains("rules/") => {
            if !st.methods.contains(&m) && METHODS.contains(&m) {
                return json!({"error": "No such method found!"});
            }
            match m {
                "command/register-binding" => {
                    st.next += 1;
                    let mut what = data["binding"].as_str().unwrap().to_owned();
                    if data["mode"] == "release" {
                        what += " up";
                    }
                    st.binds.insert(st.next, (me, what));
                    json!({"result": "ok", "binding-id": st.next})
                }
                "command/unregister-binding" => {
                    st.binds.remove(&data["binding-id"].as_u64().unwrap());
                    ok
                }
                "window-rules/events/watch" => {
                    let names: Vec<String> = data["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|e| e.as_str().unwrap().to_owned())
                        .collect();
                    if st.old && names.iter().any(|n| n == MODIFIERS) {
                        return json!({"error": format!("Event not found: \"{MODIFIERS}\"")});
                    }
                    st.subs.push((me, names, c.try_clone().unwrap()));
                    ok
                }
                "window-rules/list-outputs" => {
                    let a = json!({"x": 0, "y": 0, "width": 1280, "height": 720});
                    json!([{"id": 1, "name": "M", "geometry": a, "workarea": a}])
                }
                "window-rules/list-views" => json!([st.focused]),
                "window-rules/get-focused-view" | "window-rules/view-info" => {
                    json!({"result": "ok", "info": st.focused})
                }
                _ => {
                    st.changes.push((m.to_owned(), data.clone()));
                    ok
                }
            }
        }
        "wayfire/configuration" => json!({"api-version": st.api}),
        "wayfire/list-config-options" => json!({"result": "ok", "options": st.user}),
        _ => json!({"error": "No such method found!"}),
    }
}

impl MockWayfire {
    fn start(change: impl FnOnce(&mut State)) -> Self {
        let rt = TempDir::new("w");
        let mut st = State {
            methods: METHODS.to_vec(),
            user: json!({}),
            focused: view(7, "app", "App", 1),
            api: 20_260_726,
            ..State::default()
        };
        change(&mut st);
        let state = Arc::new(Mutex::new(st));
        let l = UnixListener::bind(rt.path().join("wayfire-w-.socket")).unwrap();
        let st = state.clone();
        std::thread::spawn(move || {
            for (me, mut c) in (0..).zip(l.incoming().flatten()) {
                let st = st.clone();
                std::thread::spawn(move || {
                    while let Some(m) = read_msg(&mut c) {
                        // Answered under the lock: events never overtake it.
                        let mut s = st.lock().unwrap();
                        let method = m["method"].as_str().unwrap();
                        let a = answer(&mut s, me, &c, method, &m["data"]);
                        write_msg(&mut c, &a);
                    }
                    // As Wayfire does: a client's binds go with it.
                    let mut s = st.lock().unwrap();
                    s.binds.retain(|_, (owner, _)| *owner != me);
                    s.subs.retain(|(owner, ..)| *owner != me);
                });
            }
        });
        Self { rt, state }
    }

    fn spawn(&self) -> Child {
        spawn_in(&self.rt, &[])
    }

    fn child(&self) -> Child {
        let mut c = self.spawn();
        let ready = c.until(|v| v["ev"] == "ready");
        assert_eq!(ready["desktop"], "wayfire");
        assert!(self.binds().is_empty(), "nothing before activate");
        let r = c.ask(r#"{"id":99,"op":"activate"}"#);
        assert_eq!(r["ok"], true, "{r}");
        c
    }

    fn binds(&self) -> Vec<String> {
        let s = self.state.lock().unwrap();
        let mut all: Vec<String> = s.binds.values().map(|(_, b)| b.clone()).collect();
        all.sort();
        all
    }

    fn event(&self, v: &Value) {
        self.state.lock().unwrap().event(v);
    }

    fn modifiers(&self) {
        self.event(&json!({"event": MODIFIERS, "state": {}}));
    }

    /// The bind runs, if it is there.
    fn runs(&self, binding: &str) -> bool {
        self.state.lock().unwrap().runs(binding)
    }

    /// A modifier key goes down: its bind, then the change.
    fn press(&self, binding: &str) {
        self.press_slowly(binding, Duration::ZERO);
    }

    /// The change is read `late` after the bind. Wayfire answers nothing in
    /// between.
    fn press_slowly(&self, binding: &str, late: Duration) {
        let mut s = self.state.lock().unwrap();
        assert!(s.runs(binding), "{binding} is not bound");
        std::thread::sleep(late);
        s.event(&json!({"event": MODIFIERS, "state": {}}));
    }
}

fn spawn_in(rt: &TempDir, env: &[(&str, &str)]) -> Child {
    let me = std::process::id().to_string();
    let dir = rt.path().display().to_string();
    let bus = format!("unix:path={dir}/bus");
    let mut all = vec![
        ("XDG_RUNTIME_DIR", dir.as_str()),
        ("HOME", dir.as_str()),
        ("WAYLAND_DISPLAY", "w"),
        ("XDG_CURRENT_DESKTOP", "Wayfire:wlroots"),
        ("DBUS_SESSION_BUS_ADDRESS", bus.as_str()),
        ("WLROOTS_BRIDGE_TEST_QW_PATIENT", "1"),
    ];
    all.extend(env);
    Child(Watcher::spawn_args(
        &["quick-write", "--own-pid", &me, "--hud-title", "T"],
        &all,
    ))
}

struct Child(Watcher);

fn key_line(v: &Value) -> Option<String> {
    let is_key = ["hold", "stray", "swallowed"].iter().any(|e| v["ev"] == *e);
    let what = v["key"].as_str().or(v["vk"].as_str()).unwrap_or("stray");
    is_key.then(|| format!("{what} {}", v["down"]))
}

impl Child {
    fn until(&self, want: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + T;
        while let Some(v) = self.0.next(end.saturating_duration_since(Instant::now())) {
            if want(&v) {
                return v;
            }
        }
        panic!("no such line; stderr:\n{}", self.0.stderr_text());
    }

    fn ask(&mut self, line: &str) -> Value {
        let id = serde_json::from_str::<Value>(line).unwrap()["id"].clone();
        self.0.send(line);
        self.until(|v| v["id"] == id)
    }

    fn set_keys(&mut self) -> Value {
        self.ask(r#"{"id":1,"op":"set-keys","talk":"right-control+right-shift","card":"off","dictate":"right-control"}"#)["result"].clone()
    }

    /// Exactly these come next, however long that takes.
    #[track_caller]
    fn lines(&self, want: &[&str]) {
        let end = Instant::now() + T;
        let (mut got, mut others) = (Vec::new(), Vec::new());
        while got.len() < want.len() && Instant::now() < end {
            if let Some(v) = self.0.next(MS(100)) {
                match key_line(&v) {
                    Some(l) => got.push(l),
                    None => others.push(v),
                }
            }
        }
        let said = self.0.stderr_text();
        assert_eq!(got, want, "{others:?} stderr:\n{said}");
    }

    /// What comes within `d`.
    fn key_lines(&self, d: Duration) -> Vec<String> {
        let end = Instant::now() + d;
        let mut out = Vec::new();
        while let Some(v) = self.0.next(end.saturating_duration_since(Instant::now())) {
            out.extend(key_line(&v));
        }
        out
    }
}

const HOLD_BINDS: [&str; 4] = [
    "<ctrl> KEY_RIGHTSHIFT",
    "<shift> KEY_RIGHTCTRL",
    "KEY_RIGHTCTRL",
    "KEY_RIGHTSHIFT",
];

#[test]
fn a_hold_a_pair_and_other_modifiers() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    assert_eq!(c.set_keys()["bound"], json!(["dictate", "talk"]));
    assert_eq!(m.binds(), HOLD_BINDS);
    m.press("KEY_RIGHTCTRL");
    c.lines(&["dictate true"]);
    assert!(m.binds().contains(&"<ctrl> KEY_LEFTSHIFT".to_owned()));
    m.modifiers();
    c.lines(&["dictate false"]);
    assert!(
        wait_for(T, || m.binds() == HOLD_BINDS),
        "the others are free"
    );
    // The pair, then the first key goes up.
    m.press("KEY_RIGHTSHIFT");
    m.press("<shift> KEY_RIGHTCTRL");
    c.lines(&["talk true"]);
    m.modifiers();
    c.lines(&["talk false"]);
    m.modifiers();
    assert!(c.key_lines(MS(200)).is_empty(), "the second key");
    // Left Shift into a hold.
    m.press("KEY_RIGHTCTRL");
    c.lines(&["dictate true"]);
    m.press("<ctrl> KEY_LEFTSHIFT");
    c.lines(&["stray null"]);
    m.modifiers();
    c.lines(&["dictate false"]);
    // Left Ctrl changes nothing: that must not hide the release.
    m.press("KEY_RIGHTCTRL");
    c.lines(&["dictate true"]);
    m.runs("<ctrl> KEY_LEFTCTRL");
    c.lines(&["stray null"]);
    m.modifiers();
    c.lines(&["dictate false"]);
    assert!(c.key_lines(MS(200)).is_empty());
}

/// The two events of one press are read long after each other: that says nothing
/// about the key.
#[test]
fn a_moment_without_time() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    c.set_keys();
    for late in [80, 120] {
        m.press_slowly("KEY_RIGHTCTRL", MS(late));
        c.lines(&["dictate true"]);
        m.modifiers();
        c.lines(&["dictate false"]);
    }
    // The same for a second key.
    m.press("KEY_RIGHTCTRL");
    c.lines(&["dictate true"]);
    m.press_slowly("<ctrl> KEY_LEFTSHIFT", MS(120));
    c.lines(&["stray null"]);
    m.modifiers();
    c.lines(&["dictate false"]);
    assert_eq!(c.set_keys()["bound"], json!(["dictate", "talk"]));
    assert!(wait_for(T, || m.binds() == HOLD_BINDS));
}

/// Wayfire tells nobody that its configuration changed.
#[test]
fn a_key_the_user_takes_later() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    c.set_keys();
    let ini = |text: &str, user: Value| {
        m.state.lock().unwrap().user = user;
        let dir = m.rt.path().join(".config");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("wayfire.ini"), text).unwrap();
    };
    let bind = json!([["ptt", "x", "KEY_RIGHTSHIFT"]]);
    ini("one", json!({"command": {"bindings": {"value": bind}}}));
    let v = c.until(|v| v["ev"] == "error");
    let why = "the talk key is off: Right Shift is already used by your Wayfire configuration ([command] ptt)";
    assert_eq!(v["msg"], why);
    assert_eq!(m.binds(), ["KEY_RIGHTCTRL"]);
    let v = c.until(|v| v["ev"] == "caps");
    assert_eq!(v["keys"]["bound"], json!(["dictate"]), "{v}");
    let keys = c.ask(r#"{"id":4,"op":"recheck"}"#)["result"]["keys"].clone();
    assert_eq!(keys["detail"]["talk"]["code"], "owned", "{keys}");
    ini("one, two", json!({}));
    assert!(wait_for(T, || m.binds() == HOLD_BINDS), "free again");
    let v = c.until(|v| v["ev"] == "caps");
    assert_eq!(v["keys"]["bound"], json!(["dictate", "talk"]), "{v}");
    m.press("KEY_RIGHTCTRL");
    m.press("<ctrl> KEY_RIGHTSHIFT");
    c.lines(&["talk true"]);
}

#[test]
fn a_key_that_is_no_modifier_is_given_back() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    c.set_keys();
    // A Compose key: the bind runs, no modifier changes.
    assert!(m.runs("KEY_RIGHTCTRL"));
    let v = c.until(|v| v["ev"] == "hold" || v["ev"] == "caps");
    let free = || !m.binds().iter().any(|b| b.contains("KEY_RIGHTCTRL"));
    assert!(wait_for(T, free), "{:?}", m.binds());
    let detail = &v["keys"]["detail"];
    assert_eq!(detail["dictate"]["code"], "no-release", "{v}");
    assert!(c.key_lines(MS(500)).is_empty());
}

#[test]
fn taken_keys_and_the_binds_of_the_user() {
    let m = MockWayfire::start(|s| {
        s.user = json!({
            "command": {
                "release_bindings": {"value": [["ptt", "x", "KEY_RIGHTCTRL | <alt> KEY_F9"]]},
                "bindings": {"value": [["t", "x", "KEY_TAB"]]},
            },
            "core": {"close_top_view": {"value": "<super> KEY_Q | <alt> KEY_F4"}},
        });
    });
    let mut c = m.child();
    let r = c.set_keys();
    assert_eq!(r["bound"], json!([]));
    let why = r["refused"]["dictate"].as_str().unwrap();
    assert!(why.contains("Right Ctrl is already used") && why.contains("ptt"));
    c.ask(r#"{"id":2,"op":"swallow","keys":["escape","tab","ctrl-return"]}"#);
    assert_eq!(
        m.binds(),
        ["<ctrl> KEY_ENTER", "KEY_ESC"],
        "Tab stays theirs"
    );
    m.runs("KEY_ESC");
    c.lines(&["escape true", "escape false"]);
    c.ask(r#"{"id":3,"op":"swallow-off"}"#);
    assert!(m.binds().is_empty());
}

#[test]
fn the_card_gives_the_focus_back() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    let me = std::process::id();
    let hud = json!({"event": "view-mapped", "view": view(8, "com.anthropic.Claude", "T", me)});
    m.event(&hud);
    std::thread::sleep(MS(150));
    assert!(m.state.lock().unwrap().changes.is_empty(), "not prepared");
    c.ask(r#"{"id":4,"op":"hud","action":"prepare"}"#);
    // Another window, also of the app, is left alone.
    m.event(
        &json!({"event": "view-mapped", "view": view(9, "com.anthropic.Claude", "Claude", me)}),
    );
    m.event(&json!({"event": "view-focused", "view": view(9, "x", "X", 1)}));
    m.event(&hud);
    let changes = || m.state.lock().unwrap().changes.clone();
    assert!(wait_for(T, || changes().len() >= 3), "{:?}", changes());
    let on_top = json!({"view_id": 8, "state": true});
    assert_eq!(
        changes(),
        [
            ("wm-actions/set-always-on-top".into(), on_top),
            (
                "window-rules/configure-view".into(),
                json!({"id": 8, "sticky": true})
            ),
            ("window-rules/focus-view".into(), json!({"id": 9})),
        ]
    );
}

#[test]
fn nothing_is_left_behind() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    c.set_keys();
    c.ask(r#"{"id":2,"op":"swallow","keys":["escape"]}"#);
    c.ask(r#"{"id":98,"op":"deactivate"}"#);
    assert!(wait_for(T, || m.binds().is_empty()), "deactivate");
    c.ask(r#"{"id":97,"op":"activate"}"#);
    c.set_keys();
    assert_eq!(m.binds(), HOLD_BINDS);
    c.0.child.kill().unwrap();
    assert!(wait_for(T, || m.binds().is_empty()), "a kill");
    let mut c = m.child();
    c.set_keys();
    c.0.close_stdin();
    assert!(c.0.wait(T).success());
    assert!(wait_for(T, || m.binds().is_empty()), "end of input");
}

#[test]
fn the_plugins_are_a_step_for_the_user() {
    // No socket at all.
    let rt = TempDir::new("w");
    let ini = rt.path().join("my wayfire.ini");
    std::fs::write(&ini, "[core]\nplugins = \\\n  alpha \\\n  command\n").unwrap();
    let file = ini.display().to_string();
    let mut c = spawn_in(&rt, &[("WAYFIRE_CONFIG_FILE", &file)]);
    let v = c.until(|_| true);
    assert_eq!(v["ev"], "unavailable");
    let step = &v["setup"][0];
    assert_eq!(step["id"], "wayfire-plugins");
    assert_eq!(step["for"], json!(["keys", "window", "hud"]));
    assert_eq!(step["run"], false);
    assert!(c.0.wait(T).success());
    // The command does what the text says.
    let sh = std::process::Command::new("sh")
        .args(["-c", step["command"].as_str().unwrap()])
        .status();
    assert!(sh.unwrap().success());
    assert_eq!(
        std::fs::read_to_string(&ini).unwrap(),
        "[core]\nplugins = ipc ipc-rules wm-actions \\\n  alpha \\\n  command\n"
    );
    // One plugin is missing.
    let m = MockWayfire::start(|s| s.methods.retain(|m| !m.starts_with("wm-")));
    let v = m.spawn().until(|_| true);
    assert!(v["reason"].as_str().unwrap().contains("(wm-actions)"));
    // Wayfire 0.9.
    let m = MockWayfire::start(|s| s.old = true);
    let v = m.spawn().until(|_| true);
    assert_eq!(v["reason"], "Quick write needs Wayfire 0.10 or newer");
    assert!(v["setup"].is_null(), "nothing the user could turn on");
}

#[test]
fn the_end_of_wayfire_is_the_end() {
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    c.set_keys();
    for (_, _, s) in &m.state.lock().unwrap().subs {
        s.shutdown(std::net::Shutdown::Both).unwrap();
    }
    assert!(!c.0.wait(T).success());
}

#[test]
fn a_function_key_as_hold_key() {
    const F8: &str = r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"left-control+right-shift","card":"left-option"}"#;
    let m = MockWayfire::start(|_| ());
    let mut c = m.child();
    let r = c.ask(F8)["result"].clone();
    assert_eq!(r["bound"], json!(["dictate", "talk", "card"]), "{r}");
    assert_eq!(r["detail"]["dictate"], json!({"cost": "taken"}));
    assert_eq!(r["detail"]["card"], json!({"cost": "alone-taken"}));
    let base = m.binds();
    assert!(base.contains(&"KEY_F8".to_owned()) && base.contains(&"KEY_F8 up".to_owned()));
    {
        // Wayfire runs them in the order they were made.
        let s = m.state.lock().unwrap();
        let of = |name: &str| *s.binds.iter().find(|(_, (_, b))| b == name).unwrap().0;
        assert!(of("KEY_F8") < of("KEY_F8 up"));
    }
    m.runs("KEY_F8");
    c.lines(&["dictate true"]);
    assert_eq!(m.binds(), base, "no other bind would run now");
    m.runs("KEY_F8 up");
    c.lines(&["dictate false"]);
    m.runs("KEY_F8");
    m.runs("KEY_F8 up");
    assert!(c.key_lines(MS(600)).is_empty(), "a tap");
    // A modifier key into the hold.
    m.runs("KEY_F8");
    c.lines(&["dictate true"]);
    m.modifiers();
    c.lines(&["stray null"]);
    m.modifiers();
    m.runs("KEY_F8 up");
    c.lines(&["dictate false"]);
    // Left keys.
    m.press("KEY_LEFTALT");
    c.lines(&["card true"]);
    m.modifiers();
    c.lines(&["card false"]);
    c.ask(r#"{"id":5,"op":"pause-keys","on":true}"#);
    assert!(m.binds().is_empty());
    c.ask(r#"{"id":5,"op":"pause-keys","on":false}"#);
    assert_eq!(m.binds(), base);
    c.0.child.kill().unwrap();
    assert!(wait_for(T, || m.binds().is_empty()), "a kill");
}

#[test]
fn no_function_key_where_wayfire_would_crash() {
    let m = MockWayfire::start(|s| s.api = 20_250_822);
    let mut c = m.child();
    let r = c.ask(r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"right-option"}"#);
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["card"]));
    assert_eq!(r["refused"]["dictate"], "F8 needs Wayfire 0.11 or newer");
    assert_eq!(r["detail"]["dictate"], json!({"code": "unsupported"}));
    assert_eq!(m.binds(), ["KEY_RIGHTALT"]);
}
