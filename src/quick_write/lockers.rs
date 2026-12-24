//! Is the screen locked? For compositors that do not say it themselves: by the
//! lock program, and by what logind was told.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Lock programs for `ext-session-lock`: they run exactly as long as the screen
/// is locked.
pub const ANY: [&str; 4] = ["swaylock", "gtklock", "waylock", "hyprlock"];

/// Does one of `programs` run for the compositor whose socket is `sock`? `var`:
/// the environment variable that names it.
pub fn running(programs: &[&str], var: &str, sock: &Path) -> bool {
    running_in(Path::new("/proc"), programs, var, sock)
}

fn running_in(proc_dir: &Path, programs: &[&str], var: &str, sock: &Path) -> bool {
    // One that names another compositor locks that one.
    let elsewhere = |dir: &Path| {
        std::fs::read(dir.join("environ")).is_ok_and(|env| {
            env.split(|b| *b == 0)
                .find_map(|v| v.strip_prefix(var.as_bytes())?.strip_prefix(b"="))
                .is_some_and(|s| s != sock.as_os_str().as_bytes())
        })
    };
    std::fs::read_dir(proc_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            name.to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path())
        .filter(|p| {
            std::fs::read_to_string(p.join("comm"))
                .is_ok_and(|c| programs.contains(&super::probe::unwrapped(c.trim_end())))
        })
        // One that has ended but that nobody has waited for locks nothing.
        .filter(|p| {
            !std::fs::read_to_string(p.join("stat")).is_ok_and(|s| {
                s.rsplit_once(") ")
                    .is_some_and(|(_, s)| s.starts_with(['Z', 'X']))
            })
        })
        .any(|p| !elsewhere(&p))
}

/// `LockedHint` of the session this process belongs to. `None`: unknown.
/// Whether the compositor sets it at all is for the caller to know.
pub fn logind_hint() -> Option<bool> {
    const LOGIN: &str = "org.freedesktop.login1";
    // A bus that hangs keeps its thread: one is enough. Whoever asks meanwhile
    // waits for that answer: an older one would hold back a paste right after the
    // screen was unlocked.
    static ASKING: AtomicBool = AtomicBool::new(false);
    static LAST: Mutex<Option<bool>> = Mutex::new(None);
    const LIMIT: Duration = Duration::from_millis(300);
    let id = std::env::var("XDG_SESSION_ID")
        .ok()
        .filter(|i| !i.is_empty())?;
    let read = async move || -> zbus::Result<bool> {
        let bus = zbus::Connection::system().await?;
        let manager = (
            LOGIN,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        );
        let reply = bus
            .call_method(
                Some(manager.0),
                manager.1,
                Some(manager.2),
                "GetSession",
                &(&*id,),
            )
            .await?;
        let session: zbus::zvariant::OwnedObjectPath = reply.body().deserialize()?;
        let reply = bus
            .call_method(
                Some(LOGIN),
                &session,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.login1.Session", "LockedHint"),
            )
            .await?;
        let hint: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
        Ok(bool::try_from(hint)?)
    };
    let last = || LAST.lock().unwrap_or_else(|p| p.into_inner());
    if ASKING.swap(true, Ordering::SeqCst) {
        let until = Instant::now() + LIMIT;
        while ASKING.load(Ordering::SeqCst) {
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        return *last();
    }
    crate::ax::with_deadline(LIMIT, move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let hint = rt.ok().and_then(|rt| rt.block_on(read()).ok());
        *LAST.lock().unwrap_or_else(|p| p.into_inner()) = hint;
        ASKING.store(false, Ordering::SeqCst);
        hint
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_programs() {
        let d = std::env::temp_dir().join(format!("wlroots-bridge-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let put = |pid: &str, comm: &str| {
            std::fs::create_dir_all(d.join(pid)).unwrap();
            std::fs::write(d.join(pid).join("comm"), format!("{comm}\n")).unwrap();
        };
        put("10", "bash");
        put("self", "swaylock");
        let ours = Path::new("/run/sway.1");
        let runs = |sock: &Path| running_in(&d, &ANY, "SWAYSOCK", sock);
        assert!(!runs(ours));
        put("11", "swaylock");
        assert!(runs(ours));
        // nixpkgs; the kernel cuts the name at 15 bytes.
        for nix in [".swaylock-wrapp", ".gtklock-wrappe", ".waylock-wrappe"] {
            put("11", nix);
            assert!(runs(ours), "{nix}");
        }
        // Another sway (one inside the other) has its own locker.
        let env = |sock: &str| {
            std::fs::write(d.join("11/environ"), format!("A=1\0SWAYSOCK={sock}\0")).unwrap();
        };
        env("/run/sway.2");
        assert!(!runs(ours));
        env("/run/sway.1");
        assert!(runs(ours));
        assert!(running_in(&d, &ANY, "WAYFIRE_SOCKET", Path::new("/w")));
        let state = |s: &str| {
            std::fs::write(d.join("11/stat"), format!("11 (swaylock) {s} 1 11")).unwrap();
        };
        state("Z");
        assert!(!runs(ours), "ended, not yet waited for");
        state("S");
        assert!(runs(ours));
        put("11", "hyprlock");
        assert!(runs(ours));
        put("11", "hypridle");
        assert!(!runs(ours));
        let _ = std::fs::remove_dir_all(&d);
    }
}
