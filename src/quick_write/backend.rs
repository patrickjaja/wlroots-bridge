//! What Quick write needs from a compositor. One implementation per
//! compositor (`sway`, `hypr`, `niri`, `umbriel`, `wayfire`); everything else in this
//! module is shared.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::Result;

use super::hold::{Combo, KeyEvent, Roles};
use super::proto::{Caps, Refused, Role, SwallowKey};
use crate::output::Rect;

/// A window as the compositor's IPC reports it. Rects are global logical px.
#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    /// Non-zero, stable while the window lives, never reused by the compositor.
    pub id: u64,
    pub pid: Option<u32>,
    /// Wayland app id, or the X11 class.
    pub app_id: String,
    /// X11 only: `WM_CLASS` instance.
    pub instance: Option<String>,
    pub title: String,
    pub rect: Option<Rect>,
    /// The client's own area (borders excluded).
    pub content: Option<Rect>,
    /// Scale of the window's output.
    pub scale: f64,
    /// Usable area of the workspace the window is on (panels excluded).
    pub workarea: Option<Rect>,
}

/// Which windows are Quick write's own card (the HUD).
#[derive(Debug, Clone)]
pub struct HudMatch {
    /// App id (XWayland: class), exact. Profiles differ here, not in the title.
    pub app_id: String,
    pub title: String,
}

impl HudMatch {
    pub fn is_hud(&self, w: &Win, own_pid: u32) -> bool {
        w.pid == Some(own_pid) && w.title == self.title && w.app_id == self.app_id
    }

    /// The app id as an anchored regular expression.
    pub fn app_id_regex(&self) -> String {
        format!("^{}$", regex_escape(&self.app_id))
    }

    pub fn title_regex(&self) -> String {
        format!("^{}$", regex_escape(&self.title))
    }
}

/// Escape for PCRE2 (sway) and RE2 (Hyprland): every ASCII character that is
/// not a letter, digit, space, `_` or `-` gets a backslash.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_ascii() && !c.is_ascii_alphanumeric() && !matches!(c, ' ' | '_' | '-') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Window queries and focus. Called from the main loop and from the worker
/// thread; every call must be bounded in time.
pub trait Windows: Send + Sync {
    /// The window with keyboard focus; `None` when nothing (or something
    /// that is not a window) has it.
    fn focused(&self) -> Result<Option<Win>>;
    fn list(&self) -> Result<Vec<Win>>;
    fn focus(&self, id: u64) -> Result<()>;

    /// Usable area and scale of the screen the pointer is on, if known.
    fn pointer_area(&self) -> Option<(Rect, f64)> {
        None
    }

    /// Is the session locked? `None`: cannot be told. For the last look before
    /// keys are sent; events come from [`Backend::locked`].
    fn locked(&self) -> Option<bool> {
        None
    }

    /// The configured keyboard layout, counted from 0, by which the compositor
    /// takes the position of a pressed key: usually the one that is on. `None`:
    /// not known.
    fn position_layout(&self) -> Option<usize> {
        None
    }

    /// Can a bind of the user depend on where on the keyboard Ctrl+V is pressed?
    /// Asked when the keyboard layout cannot be read. `true`: yes, or not known.
    fn position_matters(&self) -> bool {
        true
    }

    fn by_id(&self, id: u64) -> Result<Option<Win>> {
        Ok(self.list()?.into_iter().find(|w| w.id == id))
    }
}

/// Something the compositor thread saw.
#[derive(Debug, Clone, PartialEq)]
pub enum Raw {
    Key(KeyEvent),
    Swallowed(SwallowKey, bool),
    /// A bind of someone else ran: another key was pressed.
    OtherBind,
    /// The focused window may have changed.
    Focus,
    /// A window appeared.
    Mapped,
    /// Runtime state must be applied again.
    Refresh(Refresh),
    /// The compositor is gone.
    Lost(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Refresh {
    /// A keyboard appeared.
    Keyboard(String),
    /// Something that could not be bound before can be now.
    Retry,
    /// The configuration was reloaded: everything added at run time is gone.
    Reload,
}

/// Raw events are stamped where they are read, so a busy main loop does not
/// stretch or shorten a key press.
pub type RawSink = Box<dyn Fn(Raw, Instant) + Send>;

/// Outcome of [`Backend::set_keys`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyReport {
    pub bound: Vec<Role>,
    pub refused: BTreeMap<Role, Refused>,
    /// What users should know about it, as sentences.
    pub notes: Vec<String>,
}

impl KeyReport {
    /// None of the roles could be bound after all.
    pub fn fail(&mut self, why: &str) {
        for role in std::mem::take(&mut self.bound) {
            self.refused.insert(role, why.to_owned().into());
        }
    }

    /// One line for users per refused role.
    pub fn problems(&self) -> impl Iterator<Item = String> {
        self.refused
            .iter()
            .map(|(role, r)| format!("the {} key is off: {}", role.as_str(), r.why))
    }
}

/// The stateful half: runtime binds and window rules. Main loop only. Every
/// method must be bounded in time and must keep working after errors.
pub trait Backend {
    /// `clipboard` and `field` are filled in by the caller.
    fn caps(&self) -> Caps;

    /// Bind exactly these roles. Roles whose key the user already uses are
    /// refused, never taken over.
    fn set_keys(&mut self, roles: &Roles) -> KeyReport;
    /// Look again at what stood in the way of the asked-for roles.
    fn recheck(&mut self) -> KeyReport;
    /// The last outcome, when the keys were bound again without a request (in
    /// [`Self::refresh`] or [`Self::tick`]). Once.
    fn bound_again(&mut self) -> Option<KeyReport>;
    /// Report every other key as [`KeyEvent::Stray`] while `held` are down
    /// (since `pressed`). The application must still get those keys. `Err`:
    /// a key can be missed, so the hold must not start.
    fn watch(&mut self, held: &Combo, pressed: Instant) -> Result<()>;
    fn unwatch(&mut self);

    /// Take exactly these keys away from applications (empty: none). Keys the
    /// user bound themselves stay theirs: one plain sentence each.
    fn swallow(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>>;

    /// Install what makes the HUD window appear without focus, above other
    /// windows. Idempotent.
    fn hud_prepare(&mut self) -> Result<()>;
    /// Make the HUD window floating and move it; global logical px.
    fn hud_place(&mut self, id: u64, x: i32, y: i32) -> Result<()>;

    /// Let the HUD take the keyboard focus and clicks (`true`), or keep both
    /// away from it. For compositors where that needs a switch.
    fn hud_open(&mut self, _open: bool) -> Result<()> {
        Ok(())
    }

    /// The HUD has the keyboard focus. For compositors where a click gives it
    /// to a window that takes no clicks: hand it back to `target` unless
    /// [`Self::hud_open`] allowed it. `true`: done.
    fn hud_took_focus(&mut self, _target: u64) -> bool {
        false
    }

    /// Is the session locked? `None`: it cannot be told.
    fn locked(&self) -> Option<bool>;

    /// The compositor itself answers [`Self::locked`]. Otherwise it is only
    /// asked while Quick write is in use (a hold, a clean-up, a card), and
    /// until a lock that was seen has ended.
    fn tells_lock(&self) -> bool {
        false
    }

    /// Apply runtime state again. Returns problems worth reporting.
    fn refresh(&mut self, what: Refresh) -> Vec<String>;

    /// The process that cleans up after this one is another one now.
    fn set_guard(&mut self, guard: super::records::Process) -> Result<()>;

    /// Deferred work; called regularly. Returns problems worth reporting.
    fn tick(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Remove what this process added, in one go and without waiting for keys;
    /// the guard does the rest from the record.
    fn shutdown(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(app_id: &str, title: &str, pid: u32) -> Win {
        Win {
            id: 1,
            pid: Some(pid),
            app_id: app_id.into(),
            instance: None,
            title: title.into(),
            rect: None,
            content: None,
            scale: 1.0,
            workarea: None,
        }
    }

    #[test]
    fn hud_identity() {
        let m = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        assert!(m.is_hud(&win("com.anthropic.Claude", "Claude Quick write", 7), 7));
        // Another profile's card has the same title.
        assert!(!m.is_hud(
            &win("com.anthropic.Claude-work", "Claude Quick write", 7),
            7
        ));
        assert!(
            !m.is_hud(&win("com.anthropic.Claude", "Claude", 7), 7),
            "main window"
        );
        assert!(!m.is_hud(&win("com.anthropic.Claude", "Claude Quick write", 8), 7));
        assert!(!m.is_hud(&win("foot", "Claude Quick write", 7), 7));
        assert_eq!(m.app_id_regex(), r"^com\.anthropic\.Claude$");
        assert_eq!(m.title_regex(), "^Claude Quick write$");
        assert_eq!(regex_escape("t[1]"), r"t\[1\]");
    }
}
