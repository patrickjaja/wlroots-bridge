//! Which desktop `quick-write` takes when several markers are set, as `doctor`
//! tells it. The sockets answer nobody: only the choice counts.

mod common;

use std::os::unix::net::UnixListener;
use std::process::Command;

use common::{BIN, TempDir};
use serde_json::Value;

/// `env`: `@` is the directory with the sockets. Everything runs on `wl-1`.
fn desktop(rt: &TempDir, env: &[(&str, &str)]) -> Value {
    let dir = rt.path().display().to_string();
    let out = Command::new(BIN)
        .arg("doctor")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", rt.path())
        .env("XDG_RUNTIME_DIR", rt.path())
        .env("WAYLAND_DISPLAY", "wl-1")
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={dir}/none"))
        .envs(env.iter().map(|(k, v)| (*k, v.replace('@', &dir))))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["quickWrite"].clone()
}

#[test]
fn a_socket_of_this_display_comes_first() {
    let rt = TempDir::new("d");
    let answers = |name: &str| {
        let l = UnixListener::bind(rt.path().join(name)).unwrap();
        std::thread::spawn(move || l.incoming().for_each(drop));
    };
    for s in [
        "sway",
        "umbriel-wl-1.sock",
        "umbriel-wl-0.sock",
        "niri.wl-1.7.sock",
        "niri.wl-0.7.sock",
        "wayfire-wl-1-.socket",
        "wayfire-wl-0-.socket",
    ] {
        answers(s);
    }
    let sway = ("SWAYSOCK", "@/sway");
    let hypr = ("HYPRLAND_INSTANCE_SIGNATURE", "x");
    let umbriel = ("UMBRIEL_SOCKET", "@/umbriel-wl-1.sock");
    let niri = ("NIRI_SOCKET", "@/niri.wl-1.7.sock");
    let wayfire = ("WAYFIRE_SOCKET", "@/wayfire-wl-1-.socket");
    let umbriel0 = ("UMBRIEL_SOCKET", "@/umbriel-wl-0.sock");
    let niri0 = ("NIRI_SOCKET", "@/niri.wl-0.7.sock");
    let wayfire0 = ("WAYFIRE_SOCKET", "@/wayfire-wl-0-.socket");
    // Left in the environment by a session that has ended.
    let niri_old = ("NIRI_SOCKET", "@/niri.wl-1.6.sock");
    let no_plugins = ("XDG_CURRENT_DESKTOP", "Wayfire:wlroots");
    for (env, want) in [
        (vec![], "other"),
        (vec![sway], "sway"),
        // Started from a sway terminal.
        (vec![sway, umbriel], "umbriel"),
        (vec![sway, niri], "niri"),
        (vec![sway, wayfire], "wayfire"),
        (vec![hypr, niri], "niri"),
        (vec![umbriel, niri, wayfire], "umbriel"),
        (vec![niri, wayfire], "niri"),
        // sway started from a terminal of the others.
        (vec![sway, umbriel0, niri0, wayfire0], "sway"),
        (vec![sway, niri_old, no_plugins], "sway"),
        // Nothing better is there.
        (vec![niri0, wayfire0], "niri"),
        (vec![umbriel0, wayfire0], "wayfire"),
        (vec![umbriel0], "other"),
        (vec![no_plugins], "wayfire"),
        (vec![("SWAYSOCK", "@/gone"), wayfire0], "wayfire"),
    ] {
        let q = desktop(&rt, &env);
        assert_eq!(q["desktop"], want, "{env:?}: {q}");
        assert_eq!(q["available"], false);
        assert_eq!(q["keys"], "none");
    }
}
