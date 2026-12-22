//! The hold keys: upstream's key names, which role a set of held keys means,
//! and the state machine that turns raw key edges into `hold` and `stray`
//! events. Pure: no compositor, no clock of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::proto::{Event, Role};

/// The keys upstream offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RightKey {
    Control,
    Shift,
    Option,
}

impl RightKey {
    pub const ALL: [RightKey; 3] = [RightKey::Control, RightKey::Shift, RightKey::Option];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "right-control" => Some(RightKey::Control),
            "right-shift" => Some(RightKey::Shift),
            "right-option" => Some(RightKey::Option),
            _ => None,
        }
    }

    /// XKB key code (evdev + 8). The physical key, whatever the layout puts
    /// on it: Right Alt is `ISO_Level3_Shift` on most non-US layouts.
    pub fn code(self) -> u8 {
        match self {
            RightKey::Control => 105,
            RightKey::Shift => 62,
            RightKey::Option => 108,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == code)
    }

    /// Key names a user's own binding of this key can use.
    pub fn keysyms(self) -> &'static [&'static str] {
        match self {
            RightKey::Control => &["Control_R"],
            RightKey::Shift => &["Shift_R"],
            RightKey::Option => &["Alt_R", "ISO_Level3_Shift"],
        }
    }

    /// What users call the key.
    pub fn label(self) -> &'static str {
        match self {
            RightKey::Control => "Right Ctrl",
            RightKey::Shift => "Right Shift",
            RightKey::Option => "Right Alt",
        }
    }
}

pub type Combo = BTreeSet<RightKey>;

/// `right-control`, `right-control+right-shift`, `off` (`None`).
pub fn parse_combo(name: &str) -> Result<Option<Combo>, String> {
    if name == "off" || name.is_empty() {
        return Ok(None);
    }
    let mut combo = Combo::new();
    for part in name.split('+') {
        let key = RightKey::parse(part).ok_or_else(|| format!("unknown key {part:?}"))?;
        if !combo.insert(key) {
            return Err(format!("{part:?} is named twice"));
        }
    }
    if combo.len() > 2 {
        return Err("more than two keys".into());
    }
    Ok(Some(combo))
}

/// Which keys mean which role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roles(pub BTreeMap<Role, Combo>);

impl Roles {
    pub fn role_of(&self, held: &Combo) -> Option<Role> {
        self.0.iter().find(|(_, c)| *c == held).map(|(r, _)| *r)
    }

    /// Every key that takes part in a role.
    pub fn keys(&self) -> BTreeSet<RightKey> {
        self.0.values().flatten().copied().collect()
    }

    /// Every two-key role as `(held first, pressed second)`, both orders.
    pub fn pairs(&self) -> Vec<(RightKey, RightKey)> {
        let mut out = Vec::new();
        for c in self.0.values() {
            let k: Vec<RightKey> = c.iter().copied().collect();
            if let [a, b] = k[..] {
                out.extend([(a, b), (b, a)]);
            }
        }
        out
    }
}

/// Measured on X11: shorter presses are no event at all.
pub fn delay(role: Role) -> Duration {
    match role {
        Role::Dictate => Duration::from_millis(400),
        Role::Talk | Role::Card => Duration::from_millis(250),
    }
}

/// How long a first key without a role of its own waits for the second one. Its
/// release can go unreported when a letter follows (Right Shift for a capital).
pub const PAIR_WAIT: Duration = Duration::from_millis(1000);

/// No hold is longer, whatever got lost: an open microphone must end. Upstream
/// stops listening after 120 s.
pub const MAX_HOLD: Duration = Duration::from_secs(125);

/// A key edge as a compositor can report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    /// `key` went down; `with`: another hold key's modifier was already down.
    /// The modifier alone does not tell left from right, so this only counts
    /// when that right key's own press was seen first.
    Press {
        key: RightKey,
        with: Option<RightKey>,
    },
    /// One of the held keys went up (with two held: the first of them).
    Release,
    /// Any other key went down while hold keys are down.
    Stray,
}

/// What the caller must do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Do {
    Emit(Event),
    /// Watch every other key while exactly these are held (replaces an
    /// earlier `Watch`).
    Watch(Combo),
    Unwatch,
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Idle,
    /// Down, not long enough yet. At `until` the role starts; without a role
    /// (these keys alone mean nothing, a second one may) the wait is over.
    Pending {
        held: Combo,
        role: Option<Role>,
        until: Instant,
    },
    /// Ends at `until` at the latest.
    Active {
        role: Role,
        until: Instant,
    },
    /// Still held after another key; only its end is left to report.
    Spoiled {
        role: Role,
        until: Instant,
    },
}

#[derive(Debug)]
pub struct HoldMachine {
    roles: Roles,
    state: State,
    release_after_stray: bool,
}

impl HoldMachine {
    /// `release_after_stray`: the compositor still reports the release of a
    /// hold key after another key went down (as upstream sees it on X11).
    /// Otherwise the hold's end follows the stray at once.
    pub fn new(release_after_stray: bool) -> Self {
        Self {
            roles: Roles::default(),
            state: State::Idle,
            release_after_stray,
        }
    }

    /// New key assignment. A running hold ends.
    pub fn set_roles(&mut self, roles: Roles) -> Vec<Do> {
        if roles == self.roles {
            return Vec::new();
        }
        self.roles = roles;
        self.reset()
    }

    /// The key state is lost (compositor reload, key set changed): end a
    /// running hold rather than leave it down for ever.
    pub fn reset(&mut self) -> Vec<Do> {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => Vec::new(),
            State::Pending { .. } => vec![Do::Unwatch],
            State::Active { role, .. } => vec![Do::Emit(up(role)), Do::Unwatch],
            // Unwatched since the stray.
            State::Spoiled { role, .. } => vec![Do::Emit(up(role))],
        }
    }

    /// The other keys cannot be watched, so the end of this hold could be
    /// missed: do not start it. A running hold ends.
    pub fn cancel(&mut self) -> Vec<Do> {
        self.reset()
    }

    /// When [`Self::tick`] has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        match self.state {
            State::Idle => None,
            State::Pending { until, .. }
            | State::Active { until, .. }
            | State::Spoiled { until, .. } => Some(until),
        }
    }

    /// Is a hold on, also one that another key has spoiled?
    pub fn in_hold(&self) -> bool {
        matches!(self.state, State::Active { .. } | State::Spoiled { .. })
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, State::Active { .. })
    }

    pub fn tick(&mut self, now: Instant) -> Vec<Do> {
        if self.deadline().is_none_or(|at| now < at) {
            return Vec::new();
        }
        match self.state {
            State::Pending {
                role: Some(role), ..
            } => {
                self.state = State::Active {
                    role,
                    until: now + MAX_HOLD,
                };
                vec![Do::Emit(Event::Hold {
                    key: role,
                    down: true,
                })]
            }
            _ => self.reset(),
        }
    }

    pub fn event(&mut self, ev: KeyEvent, now: Instant) -> Vec<Do> {
        // A deadline that passed before this event was read counts first.
        let mut out = self.tick(now);
        match ev {
            KeyEvent::Release => out.extend(self.reset()),
            KeyEvent::Stray => out.extend(self.stray()),
            KeyEvent::Press { key, with: None } => {
                // Its release was never reported: that hold is over.
                out.extend(self.reset());
                out.extend(self.begin(Combo::from([key]), now));
            }
            KeyEvent::Press {
                key,
                with: Some(first),
            } => match &self.state {
                State::Pending { held, .. } if *held == Combo::from([first]) => {
                    out.extend(self.begin(Combo::from([first, key]), now));
                }
                // A second hold key into a running hold is just another key.
                State::Active { .. } => out.extend(self.stray()),
                // The left modifier, or a hold that already ended.
                _ => {}
            },
        }
        out
    }

    fn begin(&mut self, held: Combo, now: Instant) -> Vec<Do> {
        let role = self.roles.role_of(&held);
        let out = match role {
            Some(_) => vec![Do::Watch(held.clone())],
            // Nothing can start from these keys alone, so nothing to watch.
            None => vec![Do::Unwatch],
        };
        let until = now + role.map_or(PAIR_WAIT, delay);
        self.state = State::Pending { held, role, until };
        out
    }

    /// Another key: a pending hold never happened, a running one is spoiled.
    fn stray(&mut self) -> Vec<Do> {
        match self.state {
            State::Active { role, until } if self.release_after_stray => {
                self.state = State::Spoiled { role, until };
                vec![Do::Emit(Event::Stray), Do::Unwatch]
            }
            State::Active { .. } => {
                let mut out = vec![Do::Emit(Event::Stray)];
                out.extend(self.reset());
                out
            }
            State::Spoiled { .. } => Vec::new(),
            State::Idle | State::Pending { .. } => self.reset(),
        }
    }
}

fn up(role: Role) -> Event {
    Event::Hold {
        key: role,
        down: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RightKey::{Control, Option as Opt, Shift};

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .filter_map(|(r, n)| Some((*r, parse_combo(n).unwrap()?)))
                .collect(),
        )
    }

    fn machine() -> HoldMachine {
        machine_with(false)
    }

    fn machine_with(release_after_stray: bool) -> HoldMachine {
        let mut m = HoldMachine::new(release_after_stray);
        m.set_roles(roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
            (Role::Card, "right-option"),
        ]));
        m
    }

    fn press(key: RightKey) -> KeyEvent {
        KeyEvent::Press { key, with: None }
    }

    fn press_with(first: RightKey, key: RightKey) -> KeyEvent {
        KeyEvent::Press {
            key,
            with: Some(first),
        }
    }

    /// The protocol events only.
    fn emitted(d: Vec<Do>) -> Vec<Event> {
        d.into_iter()
            .filter_map(|d| match d {
                Do::Emit(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    fn hold(key: Role, down: bool) -> Event {
        Event::Hold { key, down }
    }

    #[test]
    fn names_map_to_physical_keys() {
        assert_eq!(parse_combo("off"), Ok(None));
        assert_eq!(
            parse_combo("right-control+right-shift"),
            Ok(Some(Combo::from([Control, Shift])))
        );
        assert!(parse_combo("left-control").is_err());
        assert!(parse_combo("right-shift+right-shift").is_err());
        assert!(parse_combo("right-shift+right-control+right-option").is_err());
        assert_eq!(
            RightKey::ALL.map(RightKey::code),
            [105, 62, 108],
            "Control_R, Shift_R, Right Alt"
        );
        assert_eq!(RightKey::from_code(62), Some(Shift));
        assert_eq!(RightKey::from_code(37), None);
    }

    #[test]
    fn delays_per_role() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        for (key, role, wait) in [(Control, Role::Dictate, 400), (Opt, Role::Card, 250)] {
            let mut m = machine();
            assert_eq!(m.event(press(key), t), vec![Do::Watch(Combo::from([key]))]);
            assert_eq!(m.deadline(), Some(t + ms(wait)));
            assert!(m.tick(t + ms(wait - 1)).is_empty());
            assert_eq!(emitted(m.tick(t + ms(wait))), vec![hold(role, true)]);
            assert!(m.tick(t + ms(5000)).is_empty(), "only once");
            assert_eq!(
                emitted(m.event(KeyEvent::Release, t + ms(5001))),
                vec![hold(role, false)]
            );
        }
    }

    #[test]
    fn a_tap_is_no_event() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(
            m.event(KeyEvent::Release, t + Duration::from_millis(390)),
            vec![Do::Unwatch]
        );
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn combination_in_both_orders() {
        let ms = Duration::from_millis;
        for (first, second) in [(Control, Shift), (Shift, Control)] {
            let t = Instant::now();
            let mut m = machine();
            m.event(press(first), t);
            let d = m.event(press_with(first, second), t + ms(100));
            assert_eq!(d, vec![Do::Watch(Combo::from([Control, Shift]))]);
            // The talk delay counts from the second key; dictate never starts.
            assert!(m.tick(t + ms(349)).is_empty());
            assert_eq!(emitted(m.tick(t + ms(350))), vec![hold(Role::Talk, true)]);
            assert_eq!(
                emitted(m.event(KeyEvent::Release, t + ms(900))),
                vec![hold(Role::Talk, false)]
            );
        }
    }

    #[test]
    fn the_left_modifier_starts_nothing() {
        let t = Instant::now();
        let mut m = machine();
        // Left Ctrl held, then Right Shift: same modifier, no right-key press.
        assert!(m.event(press_with(Control, Shift), t).is_empty());
        assert_eq!(m.deadline(), None);
        assert!(m.event(KeyEvent::Release, t).is_empty());
    }

    #[test]
    fn a_key_without_its_own_role_is_not_watched() {
        let t = Instant::now();
        let mut m = machine();
        assert_eq!(m.event(press(Shift), t), vec![Do::Unwatch]);
        assert!(emitted(m.tick(t + Duration::from_secs(5))).is_empty());
    }

    #[test]
    fn stray_before_the_delay_cancels_silently() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        let d = m.event(KeyEvent::Stray, t + Duration::from_millis(50));
        assert!(emitted(d).is_empty());
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
        // The combination cannot start from the spoiled press either.
        assert!(
            m.event(press_with(Control, Shift), t + Duration::from_secs(1))
                .is_empty()
        );
    }

    #[test]
    fn stray_during_a_hold_ends_it() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            m.event(KeyEvent::Stray, t + s * 2),
            vec![
                Do::Emit(Event::Stray),
                Do::Emit(hold(Role::Dictate, false)),
                Do::Unwatch
            ]
        );
        // The late release (when a compositor does report it) adds nothing.
        assert!(emitted(m.event(KeyEvent::Release, t + s * 3)).is_empty());
        // A second hold key into a running hold is a stray too.
        m.event(press(Control), t + s * 4);
        m.tick(t + s * 5);
        assert_eq!(
            emitted(m.event(press_with(Control, Shift), t + s * 6)),
            vec![Event::Stray, hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn the_real_release_after_a_stray() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine_with(true);
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            m.event(KeyEvent::Stray, t + s * 2),
            vec![Do::Emit(Event::Stray), Do::Unwatch]
        );
        assert!(!m.is_active());
        assert!(m.event(KeyEvent::Stray, t + s * 3).is_empty(), "once");
        let more = m.event(press_with(Control, Shift), t + s * 3);
        assert!(more.is_empty(), "no new hold from a spoiled one");
        assert_eq!(
            m.event(KeyEvent::Release, t + s * 4),
            vec![Do::Emit(hold(Role::Dictate, false))]
        );
        // A tap spoiled before its delay stays silent.
        m.event(press(Control), t + s * 5);
        let quick = t + s * 5 + Duration::from_millis(50);
        assert!(emitted(m.event(KeyEvent::Stray, quick)).is_empty());
        assert!(emitted(m.event(KeyEvent::Release, quick)).is_empty());
        // The lock screen or a reload ends a spoiled hold too.
        m.event(press(Control), t + s * 6);
        m.tick(t + s * 7);
        m.event(KeyEvent::Stray, t + s * 8);
        assert_eq!(emitted(m.reset()), vec![hold(Role::Dictate, false)]);
    }

    #[test]
    fn a_lost_release_heals_on_the_next_press() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            emitted(m.event(press(Control), t + s * 2)),
            vec![hold(Role::Dictate, false)]
        );
        assert_eq!(emitted(m.tick(t + s * 3)), vec![hold(Role::Dictate, true)]);
    }

    #[test]
    fn a_late_event_does_not_lose_the_hold() {
        // The release is read long after the deadline passed (busy process):
        // both edges are still reported.
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(
            emitted(m.event(KeyEvent::Release, t + Duration::from_secs(2))),
            vec![hold(Role::Dictate, true), hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn new_roles_end_a_running_hold() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + Duration::from_secs(1));
        let same = m.roles.clone();
        assert!(
            m.set_roles(same).is_empty(),
            "unchanged keys change nothing"
        );
        assert!(m.is_active());
        assert_eq!(
            emitted(m.set_roles(Roles::default())),
            vec![hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn a_first_key_does_not_wait_for_ever() {
        // Right Shift for a capital letter: its release goes unreported. Much
        // later Left Shift + Right Ctrl looks like the pair.
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Shift), t);
        m.tick(t + PAIR_WAIT);
        let later = t + Duration::from_secs(3);
        assert!(m.event(press_with(Shift, Control), later).is_empty());
        assert_eq!(m.deadline(), None);
        // Also when no tick came in between.
        m.event(press(Shift), t);
        assert!(emitted(m.event(press_with(Shift, Control), later)).is_empty());
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn every_hold_ends() {
        let t = Instant::now();
        for spoil in [false, true] {
            let mut m = machine_with(true);
            m.event(press(Control), t);
            let on = t + Duration::from_millis(400);
            m.tick(on);
            if spoil {
                m.event(KeyEvent::Stray, on);
            }
            assert_eq!(m.deadline(), Some(on + MAX_HOLD));
            assert_eq!(
                emitted(m.tick(on + MAX_HOLD)),
                vec![hold(Role::Dictate, false)]
            );
            assert_eq!(m.deadline(), None);
        }
    }

    #[test]
    fn cancelled_before_it_starts() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(m.cancel(), vec![Do::Unwatch]);
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn pairs_and_keys() {
        let r = machine().roles;
        assert_eq!(r.keys(), BTreeSet::from([Control, Shift, Opt]));
        assert_eq!(r.pairs(), vec![(Control, Shift), (Shift, Control)]);
    }
}
