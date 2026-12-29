//! `quick-write` against a mock niri: the include line, the file with the key
//! bindings, a configuration niri refuses, keys that arrive out of order, killed
//! processes. The mock is this test binary again as a process of its own,
//! because the helper reads the environment of the process behind the socket.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{BIN, TempDir, Watcher, wait_for};
use serde_json::{Value, json};

/// Long: a busy machine must not fail a test.
const T: Duration = Duration::from_secs(30);
const HOLDS: &str = r#""op":"set-keys","talk":"right-control+right-shift","card":"right-option","dictate":"right-control""#;

// ------------------------------------------------------------------ the mock

/// Files beside the socket: `config.kdl`; `version`; `refuse`: text that makes a
/// configuration invalid; `loads`: a line for each reload.
#[test]
#[ignore = "started by the other tests"]
fn mock_niri() {
    let Some(dir) = std::env::var_os("MOCK_NIRI").map(PathBuf::from) else {
        return;
    };
    let subs: Arc<Mutex<Vec<UnixStream>>> = Arc::default();
    let l = UnixListener::bind(dir.join("niri.sock")).unwrap();
    for c in l.incoming().flatten() {
        let (dir, subs) = (dir.clone(), subs.clone());
        std::thread::spawn(move || serve(&dir, c, &subs));
    }
}

fn serve(dir: &std::path::Path, mut c: UnixStream, subs: &Mutex<Vec<UnixStream>>) {
    let mut line = String::new();
    if BufReader::new(c.try_clone().unwrap())
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let Ok(req) = serde_json::from_str::<Value>(&line) else {
        return;
    };
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let reply = match req.as_str() {
        Some("Version") => json!({"Version": read("version").trim()}),
        Some("FocusedWindow") => json!({"FocusedWindow": null}),
        Some("EventStream") => {
            let _ = c.write_all(b"{\"Ok\":\"Handled\"}\n");
            subs.lock().unwrap().push(c);
            return;
        }
        Some(other) => json!({ other: [] }),
        None if req.pointer("/Action/LoadConfigFile").is_some() => {
            std::fs::write(dir.join("loads"), read("loads") + "load\n").unwrap();
            let refuse = read("refuse");
            let all = read("config.kdl") + &read("claude-quick-write/niri.kdl");
            let failed = !refuse.is_empty() && all.contains(refuse.trim());
            for s in subs.lock().unwrap().iter_mut() {
                let _ = writeln!(s, "{}", json!({"ConfigLoaded": {"failed": failed}}));
            }
            json!("Handled")
        }
        None => json!("Handled"),
    };
    let _ = writeln!(c, "{}", json!({ "Ok": reply }));
}

struct Mock {
    rt: TempDir,
    niri: Child,
}

impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.niri.kill();
        let _ = self.niri.wait();
    }
}

impl Mock {
    /// `INCLUDE` in `config` is the right line.
    fn start(version: &str, config: &str) -> Self {
        let rt = TempDir::new("n");
        std::fs::write(rt.path().join("version"), version).unwrap();
        let niri = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "mock_niri"])
            .env("MOCK_NIRI", rt.path())
            .env("NIRI_CONFIG", rt.path().join("config.kdl"))
            .env("HOME", rt.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let me = Self { rt, niri };
        me.config(config);
        let sock = me.rt.path().join("niri.sock");
        assert!(wait_for(T, || UnixStream::connect(&sock).is_ok()));
        me
    }

    fn config(&self, text: &str) {
        let line = format!("include optional=true {:?}", self.file());
        let text = text.replace("INCLUDE", &line);
        std::fs::write(self.rt.path().join("config.kdl"), text).unwrap();
    }

    fn refuse(&self, text: &str) {
        std::fs::write(self.rt.path().join("refuse"), text).unwrap();
    }

    fn file(&self) -> PathBuf {
        self.rt.path().join("claude-quick-write/niri.kdl")
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.file()).unwrap_or_default()
    }

    /// Reloads the helper asked for so far.
    fn loads(&self) -> usize {
        let text = std::fs::read_to_string(self.rt.path().join("loads"));
        text.map_or(0, |t| t.lines().count())
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        let rt = self.rt.path().display().to_string();
        vec![
            ("NIRI_SOCKET", format!("{rt}/niri.sock")),
            ("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={rt}/bus")),
            ("XDG_RUNTIME_DIR", rt),
            ("WLROOTS_BRIDGE_TEST_QW_PATIENT", "1".into()),
        ]
    }

    fn spawn(&self) -> Watcher {
        let me = std::process::id().to_string();
        let env = self.env();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Watcher::spawn_args(&["quick-write", "--own-pid", &me, "--hud-title", "T"], &env)
    }

    fn active(&self) -> Helper {
        let mut h = Helper { w: self.spawn() };
        assert_eq!(h.until(|v| v["ev"] == "ready")["desktop"], "niri");
        assert_eq!(h.ask(r#""op":"activate""#)["ok"], true);
        h
    }

    /// What niri starts for `key`: the words after `quick-write-signal`.
    fn words(&self, key: &str, edge: &str) -> Option<Vec<String>> {
        let text = self.text();
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{key:?} ")))?;
        let from = line.find(&format!("\"quick-write-signal\" \"{edge}\""))?;
        let words = line[from..].split(';').next()?.split_whitespace().skip(1);
        Some(words.map(|w| w.trim_matches('"').to_owned()).collect())
    }

    fn run(&self, words: &[String]) {
        let status = Command::new(BIN)
            .arg("quick-write-signal")
            .args(words)
            .env_clear()
            .envs(self.env())
            .status();
        status.unwrap();
    }

    fn key(&self, key: &str, edge: &str) {
        let words = self
            .words(key, edge)
            .unwrap_or_else(|| panic!("{key} {edge} is not bound:\n{}", self.text()));
        self.run(&words);
    }
}

struct Helper {
    w: Watcher,
}

impl Helper {
    fn until(&self, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            let v = self.w.expect(T);
            if f(&v) {
                return v;
            }
        }
    }

    fn ask(&mut self, fields: &str) -> Value {
        self.w.send(&format!("{{\"id\":7,{fields}}}"));
        self.until(|v| v["id"] == 7)
    }

    fn hold(&self, key: &str, down: bool) {
        let v = self.until(|v| v["ev"] == "hold");
        assert_eq!((&v["key"], &v["down"]), (&json!(key), &json!(down)));
    }

    fn quiet(&self, ms: u64) {
        let v = self.w.quiet_for(Duration::from_millis(ms));
        assert_eq!(v, None);
    }
}

// --------------------------------------------------------------------- tests

#[test]
fn an_old_niri_is_refused() {
    let m = Mock::start("26.04 (abc)", "INCLUDE");
    let mut w = m.spawn();
    let v = w.expect(T);
    assert_eq!(v["ev"], "unavailable");
    let why = v["reason"].as_str().unwrap();
    assert!(why.contains("newer niri") && why.contains("26.04"), "{why}");
    assert!(w.wait(T).success());
    assert_eq!(m.text(), "", "nothing was written");
}

#[test]
fn the_include_line_is_a_setup_step() {
    let m = Mock::start("26.10", "binds { Mod+Q { quit; }; }");
    let mut h = Helper { w: m.spawn() };
    let v = h.until(|v| v["ev"] == "ready");
    assert_eq!(v["caps"]["keys"], "none");
    assert_eq!(v["caps"]["hud"], "none");
    let step = &v["caps"]["setup"][0];
    assert_eq!(step["id"], "niri-include");
    assert_eq!(step["for"], json!(["keys", "hud"]));
    assert_eq!(step["run"], false);
    let command = step["command"].as_str().unwrap().to_owned();
    assert_eq!(h.ask(r#""op":"activate""#)["ok"], true);
    let refused = &h.ask(HOLDS)["result"]["refused"];
    assert_eq!(refused.as_object().unwrap().len(), 3, "{refused}");
    // The command does what the text says.
    let ok = Command::new("sh")
        .args(["-c", &command])
        .env("HOME", m.rt.path())
        .status();
    assert!(ok.unwrap().success());
    let caps = h.ask(r#""op":"recheck""#)["result"]["caps"].take();
    assert_eq!(
        (&caps["keys"], &caps["setup"]),
        (&json!("modifier"), &json!([]))
    );
    let bound = h.ask(HOLDS)["result"]["bound"].take();
    assert_eq!(bound.as_array().unwrap().len(), 3);
}

#[test]
fn holds_strays_and_taken_keys() {
    let m = Mock::start("26.10", "INCLUDE");
    let mut h = m.active();
    h.ask(HOLDS);
    assert!(m.words("Ctrl+a", "down").is_none(), "only during a hold");
    m.key("Control_R", "down");
    h.hold("dictate", true);
    assert!(m.words("Ctrl+a", "down").is_some());
    m.key("Control_R", "up");
    h.hold("dictate", false);
    assert!(wait_for(T, || m.words("Ctrl+a", "down").is_none()));

    m.key("Control_R", "down");
    h.hold("dictate", true);
    m.key("Ctrl+a", "down");
    assert_eq!(h.w.expect(T)["ev"], "stray");
    m.key("Control_R", "up");
    h.hold("dictate", false);

    m.key("Control_R", "down");
    m.key("Ctrl+Shift_R", "down");
    h.hold("talk", true);
    m.key("Ctrl+Shift_R", "up");
    h.hold("talk", false);
    m.key("Control_R", "up");

    // The release overtook the press: a tap.
    m.key("Control_R", "up");
    m.key("Control_R", "down");
    h.quiet(700);

    h.ask(r#""op":"swallow","keys":["escape"]"#);
    m.key("Escape", "down");
    let v = h.w.expect(T);
    assert_eq!((&v["vk"], &v["down"]), (&json!("escape"), &json!(true)));
    m.key("Escape", "up");
    assert_eq!(h.w.expect(T)["down"], false);
    h.ask(r#""op":"hud","action":"prepare""#);
    assert!(m.text().contains("window-rule"));
    h.ask(r#""op":"quit""#);
    assert!(h.w.wait(T).success());
    assert!(!m.text().contains("spawn") && !m.text().contains("window-rule"));
}

#[test]
fn the_users_keys_stay_theirs() {
    let m = Mock::start(
        "26.10",
        "INCLUDE\nbinds {\n Control_R { quit; }\n Escape { quit; }\n}",
    );
    let mut h = m.active();
    let r = h.ask(HOLDS)["result"].take();
    assert_eq!(r["bound"], json!(["card"]));
    let why = r["refused"]["dictate"].as_str().unwrap();
    assert!(why.contains("config.kdl, line 3: Control_R"), "{why}");
    h.ask(r#""op":"swallow","keys":["escape","tab"]"#);
    assert!(m.words("Escape", "down").is_none() && m.words("Tab", "down").is_some());
}

#[test]
fn what_niri_refuses_is_taken_back() {
    let m = Mock::start("26.10", "INCLUDE");
    let mut h = m.active();
    // This version does not know our bindings.
    m.refuse("pass-through");
    let r = h.ask(HOLDS)["result"].take();
    assert_eq!(r["bound"], json!([]));
    assert!(!m.text().contains("spawn"), "a valid configuration again");
    let caps = h.ask(r#""op":"recheck""#)["result"]["caps"].take();
    assert_eq!(caps["keys"], "none");
    assert!(
        caps["notes"][0]
            .as_str()
            .unwrap()
            .contains("does not accept")
    );
    // The user's own mistake.
    m.config("INCLUDE\noops");
    m.refuse("oops");
    let r = h.ask(HOLDS)["result"].take();
    let why = r["refused"]["dictate"].as_str().unwrap().to_owned();
    assert!(why.contains("has an error"), "{why}");
    m.config("INCLUDE");
    let _ = std::fs::remove_file(m.rt.path().join("refuse"));
    assert_eq!(
        h.ask(r#""op":"set-keys","talk":"off","card":"off","dictate":"off""#)["ok"],
        true
    );
    assert_eq!(h.ask(HOLDS)["result"]["refused"], json!({}));
}

#[test]
fn killed_processes_leave_no_keys() {
    let m = Mock::start("26.10", "INCLUDE");
    let mut h = m.active();
    h.ask(HOLDS);
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    let escape = m.words("Escape", "down").unwrap();
    h.w.signal("KILL");
    assert!(wait_for(T, || !m.text().contains("spawn")), "its guard");

    // Without a guard the first key that reaches nobody does it.
    let mut h = m.active();
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    let pid = h.w.child.id();
    let record = m.file().with_file_name(format!("niri/all/{pid}.json"));
    let record: Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let guard = record["guard"]["pid"].as_u64().unwrap().to_string();
    let killed = Command::new("kill").args(["-KILL", &guard]).status();
    assert!(killed.unwrap().success());
    h.w.signal("KILL");
    h.w.wait(T);
    let stat = format!("/proc/{guard}/stat");
    assert!(wait_for(T, || {
        !std::fs::read_to_string(&stat).is_ok_and(|s| !s.contains(") Z "))
    }));
    assert!(m.words("Escape", "down").is_some());
    m.run(&escape);
    assert!(!m.text().contains("spawn"));
}

#[test]
fn a_function_key_as_hold_key() {
    let m = Mock::start("26.10", "INCLUDE\nbinds {\n F9 { quit; }\n}");
    let mut h = m.active();
    let r = h.ask(r#""op":"set-keys","dictate":"f8","talk":"left-control","card":"f9""#);
    let r = &r["result"];
    assert_eq!(r["bound"], json!(["dictate", "talk"]), "{r}");
    assert_eq!(r["detail"]["dictate"], json!({"cost": "taken"}));
    assert_eq!(
        r["detail"]["card"],
        json!({"code": "owned", "owner": "niri: config.kdl, line 3: F9"})
    );
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    let line = |key: &str| {
        let start = format!("{key:?} ");
        let text = m.text();
        let hit = text.lines().find(|l| l.trim_start().starts_with(&start));
        hit.map(str::to_owned).unwrap_or_default()
    };
    assert!(line("F8").contains("pass-through=false"));
    assert!(line("Control_L").contains("pass-through=true"));
    // Escape is the same binding with and without F8.
    m.key("F8", "down");
    h.hold("dictate", true);
    m.key("Escape", "down");
    assert_eq!(h.w.expect(T)["ev"], "stray");
    assert_eq!(h.w.expect(T)["vk"], "escape");
    m.key("Escape", "up");
    m.key("F8", "up");
    h.hold("dictate", false);
    h.ask(r#""op":"pause-keys","on":true"#);
    assert!(!m.text().contains("spawn"));
    h.ask(r#""op":"pause-keys","on":false"#);
    assert!(!line("F8").is_empty() && !line("Escape").is_empty());
    h.w.signal("KILL");
    assert!(wait_for(T, || !m.text().contains("spawn")), "its guard");
}

#[test]
fn a_function_key_hold_alone_reloads_nothing() {
    let m = Mock::start("26.12", "INCLUDE");
    let mut h = m.active();
    h.ask(r#""op":"set-keys","dictate":"f8","talk":"f9","card":"f7""#);
    h.ask(r#""op":"hud","action":"prepare""#);
    let before = m.loads();
    for (key, role) in [("F8", "dictate"), ("F9", "talk"), ("F7", "card")] {
        m.key(key, "down");
        h.hold(role, true);
        assert!(m.words("a", "down").is_none() && m.words("Ctrl+a", "down").is_none());
        m.key(key, "up");
        h.hold(role, false);
    }
    // Answered after the release was dealt with.
    h.ask(r#""op":"recheck""#);
    assert_eq!(m.loads(), before);
}

/// The app takes Escape while it listens: that, not the hold, costs the reloads.
#[test]
fn a_dictation_on_a_function_key_reloads_twice() {
    let m = Mock::start("26.12", "INCLUDE");
    let mut h = m.active();
    h.ask(r#""op":"set-keys","dictate":"f8","talk":"f9","card":"f7""#);
    h.ask(r#""op":"hud","action":"prepare""#);
    let before = m.loads();
    m.key("F8", "down");
    h.hold("dictate", true);
    h.ask(r#""op":"swallow-off""#);
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    h.ask(r#""op":"hud","action":"show","owner":3"#);
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    m.key("F8", "up");
    h.hold("dictate", false);
    h.ask(r#""op":"swallow-off""#);
    assert_eq!(m.loads(), before + 2);
}

#[test]
fn a_modifier_hold_and_the_card_keys_reload() {
    let m = Mock::start("26.12", "INCLUDE");
    let mut h = m.active();
    h.ask(HOLDS);
    let before = m.loads();
    m.key("Control_R", "down");
    h.hold("dictate", true);
    m.key("Control_R", "up");
    h.hold("dictate", false);
    assert!(wait_for(T, || m.loads() == before + 2), "watch and unwatch");
    h.ask(r#""op":"swallow","keys":["escape"]"#);
    assert_eq!(m.loads(), before + 3, "the card opens");
    h.ask(r#""op":"swallow","keys":[]"#);
    assert_eq!(m.loads(), before + 4, "the card closes");
}

#[test]
fn niri_names_function_keys_as_its_own() {
    let m = Mock::start("26.12", "INCLUDE");
    let h = Helper { w: m.spawn() };
    let v = h.until(|v| v["ev"] == "ready");
    assert_eq!(
        v["caps"]["holdKeys"]["defaults"],
        json!({"dictate": "f8", "talk": "f9", "card": "f7"})
    );
}
