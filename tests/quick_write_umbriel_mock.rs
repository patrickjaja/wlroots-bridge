//! `quick-write` against a mock Umbriel socket: what happens to the binds and to
//! the user's window rules when replies get lost, values are refused and
//! processes are killed. The mock keeps configuration values the way Umbriel
//! does: the file's, and the run-time ones over them. There is no Wayland
//! display, so nothing here gets as far as a hold.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{TempDir, Watcher, wait_for};
use serde_json::{Map, Value, json};

/// Long: a busy machine must not fail a test.
const T: Duration = Duration::from_secs(30);
const DICTATE: &str =
    r#"{"id":1,"op":"set-keys","talk":"off","card":"off","dictate":"right-control"}"#;
const PREPARE: &str = r#"{"id":2,"op":"hud","action":"prepare"}"#;
const CONTROL: &str = "cONTROL_R";
const F8: &str = "0xFfC5";

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Close the connection instead of carrying the request out.
    Drop,
    /// Carry it out, then close the connection.
    DropReply,
    Refuse,
}

#[derive(Default)]
struct State {
    file: Map<String, Value>,
    run_time: Map<String, Value>,
    /// Fault for every request that contains the text.
    fault: Option<(&'static str, Fault)>,
    subs: Vec<UnixStream>,
}

/// Our values are JSON but for the equals signs.
fn from_toml(text: &str) -> Value {
    serde_json::from_str(&text.replace("\" = ", "\": ")).expect("a TOML value")
}

impl State {
    fn effective(&self, key: &str) -> (Value, bool) {
        let own = self.run_time.get(key);
        let mut v = self.file.get(key).cloned();
        match (&mut v, own) {
            (Some(Value::Object(file)), Some(Value::Object(own))) => file.extend(own.clone()),
            (_, Some(own)) => v = Some(own.clone()),
            _ => {}
        }
        (v.unwrap_or(Value::Null), own.is_some())
    }

    fn request(&mut self, cmd: &str, args: &[String]) -> Value {
        let no = |e: &str| json!({ "err": e });
        match (cmd, args) {
            ("config-get", [key]) => match self.effective(key) {
                (Value::Null, _) => no(&format!("unknown config key: {key}")),
                (v, own) => json!({"ok": {"value": v, "override": own}}),
            },
            ("config-set", [key, value]) => {
                match (from_toml(value), self.run_time.get_mut(key)) {
                    (Value::Object(new), Some(Value::Object(old))) => old.extend(new),
                    (new, _) => drop(self.run_time.insert(key.clone(), new)),
                }
                json!({ "ok": null })
            }
            ("config-unset", [key]) => {
                let gone = match key.split_once('.') {
                    Some((table, name)) => {
                        let name: String = serde_json::from_str(name).unwrap();
                        let table = self.run_time.get_mut(table).and_then(Value::as_object_mut);
                        table.and_then(|t| t.remove(&name))
                    }
                    None => self.run_time.remove(key),
                };
                if self.run_time.get("keybinds") == Some(&json!({})) {
                    self.run_time.remove("keybinds");
                }
                match gone {
                    Some(_) => json!({ "ok": null }),
                    None => no(&format!("no runtime override at {key}")),
                }
            }
            ("windows" | "layers" | "outputs", _) => json!({ "ok": [] }),
            _ => no("unknown command"),
        }
    }

    /// Our binds that are in Umbriel.
    fn ours(&self) -> Vec<String> {
        let binds = self.effective("keybinds").0;
        let mut all: Vec<String> = binds
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, v)| v.to_string().contains("claude-qw"))
            .map(|(k, _)| k.clone())
            .collect();
        all.sort();
        all
    }

    /// `(the user's rules, how many are ours)`.
    fn rules(&self) -> (Vec<Value>, usize) {
        let all = self.effective("window_rule").0;
        let all = all.as_array().cloned().unwrap_or_default();
        let is_ours = |r: &Value| r.to_string().contains("claude-qw");
        let (ours, users): (Vec<_>, Vec<_>) = all.into_iter().partition(is_ours);
        (users, ours.len())
    }
}

struct MockUmbriel {
    rt: TempDir,
    state: Arc<Mutex<State>>,
}

fn serve(c: UnixStream, state: &Mutex<State>) {
    let mut out = c.try_clone().unwrap();
    for line in BufReader::new(c).lines().map_while(Result::ok) {
        let v: Value = serde_json::from_str(&line).unwrap();
        let mut st = state.lock().unwrap();
        if v["cmd"] == "subscribe" {
            st.subs.push(out.try_clone().unwrap());
            continue;
        }
        let fault = st.fault.filter(|(text, _)| line.contains(text));
        let args: Vec<String> =
            serde_json::from_value(v.get("args").cloned().unwrap_or(json!([]))).unwrap();
        let reply = match fault.map(|(_, f)| f) {
            Some(Fault::Drop) => return,
            Some(Fault::Refuse) => json!({"err": "ignoring something (line 3)"}),
            _ => st.request(v["cmd"].as_str().unwrap(), &args),
        };
        if fault.is_some_and(|(_, f)| f == Fault::DropReply) {
            return;
        }
        drop(st);
        let _ = writeln!(out, "{reply}");
    }
}

impl MockUmbriel {
    fn start(file: Value) -> Self {
        let rt = TempDir::new("u");
        let state = Arc::new(Mutex::new(State {
            file: file.as_object().cloned().unwrap(),
            ..State::default()
        }));
        let l = UnixListener::bind(rt.path().join("umbriel-w-9.sock")).unwrap();
        let st = state.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let st = st.clone();
                std::thread::spawn(move || serve(c, &st));
            }
        });
        Self { rt, state }
    }

    fn spawn(&self, app_id: &str, display: &str) -> Watcher {
        let me = std::process::id().to_string();
        let rt = self.rt.path().display().to_string();
        let sock = self.rt.path().join("umbriel-w-9.sock");
        Watcher::spawn_args(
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
                ("XDG_RUNTIME_DIR", &rt),
                ("HOME", &rt),
                ("UMBRIEL_SOCKET", &sock.display().to_string()),
                ("WAYLAND_DISPLAY", display),
                ("WLROOTS_BRIDGE_TEST_QW_PATIENT", "1"),
                ("DBUS_SESSION_BUS_ADDRESS", &format!("unix:path={rt}/bus")),
            ],
        )
    }

    /// Activated.
    fn child(&self, app_id: &str) -> Watcher {
        let mut w = self.spawn(app_id, "w-9");
        let ready = until(&w, |v| v["ev"] == "ready");
        assert_eq!(ready["desktop"], "umbriel");
        assert_eq!(
            ask(&mut w, r#"{"id":99,"op":"activate"}"#)["ok"],
            true,
            "{}",
            w.stderr_text()
        );
        w
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    fn untouched(&self) -> bool {
        self.with(|s| s.run_time.is_empty())
    }

    fn records(&self) -> usize {
        let base = self.rt.path().join("claude-quick-write/umbriel");
        std::fs::read_dir(base)
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    }
}

fn until(w: &Watcher, f: impl Fn(&Value) -> bool) -> Value {
    loop {
        let v = w.expect(T);
        if f(&v) {
            return v;
        }
    }
}

fn ask(w: &mut Watcher, line: &str) -> Value {
    let id = serde_json::from_str::<Value>(line).unwrap()["id"].clone();
    w.send(line);
    until(w, |v| v.get("id") == Some(&id))
}

fn users_rule() -> Value {
    json!({"match": {"app_id": "^mpv$"}, "opacity": 0.9, "default_position": {"x": 1, "y": -2, "anchor": "top"}})
}

#[test]
fn nothing_before_activate_and_nothing_left() {
    let m = MockUmbriel::start(json!({"window_rule": [users_rule()], "keybinds": {"Mod+T": "x"}}));
    let mut w = m.spawn("a", "w-9");
    let caps = until(&w, |v| v["ev"] == "ready")["caps"].clone();
    assert_eq!(
        (&caps["keys"], &caps["hud"]),
        (&json!("modifier"), &json!("managed"))
    );
    assert!(m.untouched() && m.records() == 0);
    assert_eq!(ask(&mut w, r#"{"id":99,"op":"activate"}"#)["ok"], true);
    let r = ask(&mut w, DICTATE);
    assert_eq!(r["result"]["bound"], json!(["dictate"]), "{r}");
    assert_eq!(ask(&mut w, PREPARE)["ok"], true);
    assert_eq!(m.with(|s| s.ours()), [CONTROL]);
    assert_eq!(m.with(|s| s.rules()), (vec![users_rule()], 1));
    ask(&mut w, r#"{"id":3,"op":"swallow","keys":["escape","tab"]}"#);
    assert_eq!(m.with(|s| s.ours()), [CONTROL, "eSCAPE", "tAB"]);
    ask(&mut w, r#"{"id":4,"op":"swallow-off"}"#);
    assert_eq!(m.with(|s| s.ours()), [CONTROL]);
    assert_eq!(ask(&mut w, r#"{"id":5,"op":"deactivate"}"#)["ok"], true);
    assert!(m.untouched() && m.records() == 0);
    // And again.
    ask(&mut w, r#"{"id":99,"op":"activate"}"#);
    ask(&mut w, DICTATE);
    w.close_stdin();
    assert!(w.wait(T).success());
    assert!(m.untouched() && m.records() == 0);
}

#[test]
fn keys_of_the_user_are_theirs() {
    let m = MockUmbriel::start(json!({"keybinds": {"Control_R": "spawn x", "Tab": "spawn y"}}));
    let mut w = m.child("a");
    let r = ask(&mut w, DICTATE);
    assert_eq!(r["result"]["bound"], json!([]));
    let why = r["result"]["refused"]["dictate"].as_str().unwrap();
    let want = "Right Ctrl is already used by your Umbriel configuration (Control_R)";
    assert_eq!(why, want);
    ask(&mut w, r#"{"id":3,"op":"swallow","keys":["escape","tab"]}"#);
    assert_eq!(m.with(|s| s.ours()), ["eSCAPE"]);
    // The user gives the key up, which nobody announces.
    m.with(|s| s.file.remove("keybinds"));
    let bound = || m.with(|s| s.ours().contains(&CONTROL.to_owned()));
    assert!(wait_for(T, bound), "{}", w.stderr_text());
}

#[test]
fn killed_with_another_profile_running() {
    let m = MockUmbriel::start(json!({"window_rule": [users_rule()]}));
    let (mut a, mut b) = (m.child("a"), m.child("b"));
    for w in [&mut a, &mut b] {
        ask(w, DICTATE);
        ask(w, PREPARE);
    }
    ask(&mut a, r#"{"id":3,"op":"swallow","keys":["escape"]}"#);
    assert_eq!(m.with(|s| s.rules()), (vec![users_rule()], 2));
    a.signal("KILL");
    let left = || m.with(|s| s.ours() == [CONTROL] && s.rules() == (vec![users_rule()], 1));
    assert!(wait_for(T, left), "the guard cleans up");
    b.signal("KILL");
    assert!(wait_for(T, || m.untouched() && m.records() == 0));
}

#[test]
fn rules_the_user_set_at_run_time_come_back() {
    let m = MockUmbriel::start(json!({"window_rule": [users_rule()]}));
    let own = json!([{"match": {"title": "run time"}}]);
    m.with(|s| s.run_time.insert("window_rule".into(), own.clone()));
    let mut w = m.child("a");
    ask(&mut w, PREPARE);
    assert_eq!(m.with(|s| s.rules().0), own.as_array().unwrap().clone());
    w.signal("TERM");
    assert!(w.wait(T).success());
    assert_eq!(
        m.with(|s| s.run_time.clone()),
        json!({ "window_rule": own }).as_object().unwrap().clone()
    );
}

#[test]
fn a_refused_rule_is_a_step_for_the_user() {
    let m = MockUmbriel::start(json!({"window_rule": [users_rule()]}));
    m.with(|s| s.fault = Some(("claude-qw-rule", Fault::Refuse)));
    let mut w = m.child("a");
    assert_eq!(ask(&mut w, PREPARE)["ok"], false);
    let recheck = r#"{"id":4,"op":"recheck"}"#;
    let caps = ask(&mut w, recheck)["result"]["caps"].clone();
    assert_eq!(caps["hud"], "none");
    assert_eq!(caps["setup"][0]["id"], "umbriel-window-rules");
    assert_eq!(caps["setup"][0]["for"], json!(["hud"]));
    assert!(m.untouched(), "the user's rules stay as they are");
    m.with(|s| s.fault = None);
    let caps = ask(&mut w, recheck)["result"]["caps"].clone();
    assert_eq!(
        (&caps["hud"], &caps["setup"]),
        (&json!("managed"), &json!([]))
    );
    assert_eq!(m.with(|s| s.rules()), (vec![users_rule()], 1));
}

#[test]
fn lost_replies() {
    let m = MockUmbriel::start(json!({}));
    let mut w = m.child("a");
    // Carried out, but nobody knows.
    m.with(|s| s.fault = Some(("config-set", Fault::DropReply)));
    assert_eq!(ask(&mut w, DICTATE)["result"]["bound"], json!([]));
    m.with(|s| s.fault = None);
    let bound = || m.with(|s| s.ours() == [CONTROL]);
    assert!(wait_for(T, bound), "bound again by itself");
    // The end, while Umbriel does not carry anything out: the guard goes on.
    m.with(|s| s.fault = Some(("config-unset", Fault::Drop)));
    w.close_stdin();
    w.wait(T);
    assert!(bound());
    m.with(|s| s.fault = None);
    assert!(wait_for(T, || m.untouched() && m.records() == 0));
}

#[test]
fn a_socket_of_another_display_does_not_count() {
    let m = MockUmbriel::start(json!({}));
    let w = m.spawn("a", "w-1");
    let v = w.expect(T);
    assert_eq!(v["ev"], "unavailable", "{v}");
}

#[test]
fn an_end_of_umbriel_ends_the_process() {
    let m = MockUmbriel::start(json!({}));
    let mut w = m.child("a");
    m.with(|s| {
        for c in &s.subs {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
    });
    assert!(!w.wait(T).success());
}

#[test]
fn own_hold_keys_and_a_pause() {
    let m = MockUmbriel::start(json!({"keybinds": {"F9": "spawn x", "Alt": "spawn y"}}));
    let mut w = m.child("a");
    let r = ask(
        &mut w,
        r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"f9","card":"left-option"}"#,
    );
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["dictate"]), "{r}");
    assert_eq!(
        r["detail"],
        json!({
            "dictate": {"cost": "taken"},
            "talk": {"code": "owned", "owner": "Umbriel: F9"},
            "card": {"code": "owned", "owner": "Umbriel: Alt"},
        })
    );
    assert_eq!(m.with(|s| s.ours()), [F8]);
    ask(&mut w, r#"{"id":3,"op":"swallow","keys":["escape"]}"#);
    ask(&mut w, r#"{"id":4,"op":"pause-keys","on":true}"#);
    assert!(m.with(|s| s.ours()).is_empty());
    ask(&mut w, r#"{"id":4,"op":"pause-keys","on":false}"#);
    assert_eq!(m.with(|s| s.ours()), [F8, "eSCAPE"]);
    let r = ask(
        &mut w,
        r#"{"id":1,"op":"set-keys","dictate":"f13","talk":"left-control+right-shift","card":"off"}"#,
    );
    let r = &r["result"];
    assert_eq!(r["refused"]["dictate"], "F13 cannot be used on Umbriel");
    assert_eq!(r["detail"]["dictate"], json!({"code": "unsupported"}));
    assert_eq!(r["detail"]["talk"], json!({"cost": "alone-taken"}));
    ask(
        &mut w,
        r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"off","card":"off"}"#,
    );
    w.signal("KILL");
    assert!(
        wait_for(T, || m.untouched() && m.records() == 0),
        "its guard"
    );
}

/// Umbriel tells nobody that the configuration changed.
#[test]
fn a_key_the_user_takes_later() {
    for theirs in ["f8", "F8"] {
        let m = MockUmbriel::start(json!({"keybinds": {"Mod+T": "x"}}));
        let mut w = m.child("a");
        let keys = r#"{"id":1,"op":"set-keys","dictate":"f8","talk":"right-shift","card":"off"}"#;
        let r = ask(&mut w, keys);
        assert_eq!(r["result"]["bound"], json!(["dictate", "talk"]), "{r}");
        m.with(|s| s.file["keybinds"][theirs] = "spawn x".into());
        let v = until(&w, |v| v["ev"] == "error");
        let why = format!("F8 is already used by your Umbriel configuration ({theirs})");
        assert_eq!(v["msg"], format!("the dictate key is off: {why}"));
        assert_eq!(m.with(|s| s.ours()), ["sHIFT_R"], "it is the user's again");
        let v = until(&w, |v| v["ev"] == "caps");
        assert_eq!(v["keys"]["bound"], json!(["talk"]), "{v}");
        let keys = ask(&mut w, r#"{"id":2,"op":"recheck"}"#)["result"]["keys"].clone();
        assert_eq!(keys["bound"], json!(["talk"]));
        assert_eq!(keys["detail"]["dictate"]["code"], "owned", "{keys}");
        // And back.
        m.with(|s| s.file["keybinds"].as_object_mut().unwrap().remove(theirs));
        let bound = || m.with(|s| s.ours() == [F8, "sHIFT_R"]);
        assert!(wait_for(T, bound), "{}", w.stderr_text());
        let v = until(&w, |v| v["ev"] == "caps");
        assert_eq!(v["keys"]["bound"], json!(["dictate", "talk"]), "{v}");
    }
}
