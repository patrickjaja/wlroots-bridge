//! `--ax-lease`: keep the desktop's accessibility switch (`IsEnabled`) on while
//! this process runs, through cu-atspi's lease. The lease remembers who turned
//! it on and never touches it while a screen reader runs. When this process is
//! killed, its guard gives the lease back.

use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cu_atspi::Outcome;

/// How long the exit waits; the guard finishes what is left.
const WAIT: Duration = Duration::from_millis(1000);

/// What a try to turn the switch on came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turned {
    /// It was off and is on now.
    On,
    /// On already, because of a lease that this process is part of now.
    Joined,
    /// On without us, or a screen reader runs: nothing was changed.
    LeftAlone,
    /// There is no accessibility bus.
    Absent,
    Failed,
}

fn turn_on() -> Turned {
    match cu_atspi::blocking::enable(std::process::id()) {
        Ok(Outcome::Ok(r)) if r.changed => Turned::On,
        Ok(Outcome::Ok(r)) if r.reason.as_deref() == Some("joined") => Turned::Joined,
        Ok(Outcome::Ok(_)) => Turned::LeftAlone,
        Ok(Outcome::Unavailable(u)) => {
            super::log(format!("accessibility lease: {}", u.hint));
            Turned::Absent
        }
        Err(e) => {
            super::log(format!("accessibility lease: {}", e.0));
            Turned::Failed
        }
    }
}

/// The holds of one activation. Another program can turn the switch off while
/// Quick write runs, so the lease's thread looks at it again at the start of
/// every hold. Does nothing without a lease, or when the first try found no
/// accessibility bus.
#[derive(Clone, Default)]
pub struct Holds(Arc<(Mutex<Looks>, Condvar)>);

#[derive(Default)]
struct Looks {
    /// The lease's thread takes requests.
    open: bool,
    ended: bool,
    /// Holds that began, and how many of them were looked at.
    begun: u64,
    seen: u64,
    /// The switch was off, and no probe was told yet.
    was_off: bool,
}

impl Holds {
    /// A hold that found the switch off.
    #[cfg(test)]
    pub fn found_it_off() -> Self {
        let h = Self::default();
        h.looks().was_off = true;
        h
    }

    /// A hold whose look never ends.
    #[cfg(test)]
    pub fn hanging() -> Self {
        let h = Self::default();
        h.looks().open = true;
        h.begin();
        h
    }

    fn looks(&self) -> MutexGuard<'_, Looks> {
        self.0.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A hold begins. Never waits. Call it before the app hears of the hold:
    /// its probe follows at once.
    pub fn begin(&self) {
        let mut l = self.looks();
        if l.open {
            l.begun += 1;
            l.was_off = false;
            self.0.1.notify_all();
        }
    }

    /// Was the switch off when the hold began, and is it on now? Waits for the
    /// look that is under way, at most until `until`. `true` only once per hold.
    pub fn was_off(&self, until: Instant) -> bool {
        let mut l = self.looks();
        while l.open && l.seen < l.begun {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let woken = self.0.1.wait_timeout(l, left);
            l = woken.unwrap_or_else(|p| p.into_inner()).0;
        }
        std::mem::take(&mut l.was_off)
    }

    /// On the lease's thread: the first try, whose outcome goes to `first`, then
    /// the holds until [`Self::end`]. Holds that began during one look share the
    /// next.
    ///
    /// Only a first try without a bus is final: that desktop has none. Later the
    /// same answer can be a bus that was slow once, and the next hold looks again.
    fn serve(&self, turn_on: impl Fn() -> Turned, first: impl FnOnce(Turned)) {
        let turned = turn_on();
        first(turned);
        if turned == Turned::Absent {
            return;
        }
        let mut l = self.looks();
        l.open = !l.ended;
        while l.open {
            if l.seen == l.begun {
                l = self.0.1.wait(l).unwrap_or_else(|p| p.into_inner());
                continue;
            }
            let now = l.begun;
            drop(l);
            let turned = turn_on();
            if turned == Turned::On {
                super::log("accessibility lease: the switch was turned off, it is on again");
            }
            l = self.looks();
            l.seen = now;
            l.was_off |= turned == Turned::On;
            self.0.1.notify_all();
        }
    }

    fn end(&self) {
        let mut l = self.looks();
        l.ended = true;
        l.open = false;
        self.0.1.notify_all();
    }
}

pub struct Lease {
    /// Closed when the thread has ended.
    ended: Receiver<()>,
    holds: Holds,
}

impl Lease {
    /// Returns at once; the bus work happens on a thread.
    /// `holds`: a new one, which is served until [`Self::give_back`].
    pub fn take(holds: Holds) -> Self {
        let (tx, ended) = mpsc::channel();
        let looks = holds.clone();
        let work = move || {
            // Dropped at the end of the thread.
            let _ended = tx;
            looks.serve(turn_on, |_| {});
        };
        if let Err(e) = std::thread::Builder::new()
            .name("ax-lease".into())
            .spawn(work)
        {
            super::log(format!("accessibility lease: {e}"));
        }
        Self { ended, holds }
    }

    /// `false`: not given back yet; see [`restore`].
    pub fn give_back(self) -> bool {
        self.holds.end();
        // Give back only what was taken: wait for a lease still in progress.
        self.ended.recv_timeout(WAIT) != Err(mpsc::RecvTimeoutError::Timeout) && restore()
    }
}

/// Give back this process's lease, if it has one. `false`: no answer.
pub fn restore() -> bool {
    crate::ax::with_deadline(WAIT, || {
        cu_atspi::blocking::restore(std::process::id())
            .inspect_err(|e| super::log(format!("the accessibility lease: {}", e.0)))
            .ok()
    })
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// Runs `check` next to a lease thread whose tries end like this, the
    /// first one at the start.
    fn with(answers: &[Turned], check: impl FnOnce(&Holds, &AtomicU32)) {
        let (holds, looks) = (Holds::default(), AtomicU32::new(0));
        std::thread::scope(|s| {
            s.spawn(|| {
                holds.serve(
                    || {
                        let n = looks.fetch_add(1, Ordering::SeqCst) as usize;
                        answers[n]
                    },
                    |_| {},
                );
            });
            while !holds.looks().open {
                std::thread::yield_now();
            }
            check(&holds, &looks);
            holds.end();
        });
    }

    #[test]
    fn one_look_per_hold_and_one_second_probe() {
        use Turned::{Joined, LeftAlone, On};
        with(&[On, Joined, On, LeftAlone, On], |h, looks| {
            assert!(!h.was_off(soon()), "no hold yet");
            assert_eq!(looks.load(Ordering::SeqCst), 1);
            h.begin();
            assert!(!h.was_off(soon()), "it was on");
            h.begin();
            assert!(h.was_off(soon()));
            assert!(!h.was_off(soon()), "told once");
            assert_eq!(looks.load(Ordering::SeqCst), 3);
            for was_off in [false, true] {
                h.begin();
                assert_eq!(h.was_off(soon()), was_off);
            }
            assert_eq!(looks.load(Ordering::SeqCst), 5);
        });
    }

    #[test]
    fn a_desktop_without_a_bus_is_not_asked_again() {
        let (h, tries) = (Holds::default(), AtomicU32::new(0));
        let absent = || {
            tries.fetch_add(1, Ordering::SeqCst);
            Turned::Absent
        };
        let mut told = None;
        h.serve(absent, |t| told = Some(t));
        assert_eq!(told, Some(Turned::Absent));
        for _ in 0..3 {
            h.begin();
            assert!(!h.was_off(soon()));
        }
        assert_eq!(tries.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failure_is_not_the_end() {
        use Turned::{Absent, Failed, Joined, On};
        for first in [Failed, Joined] {
            with(&[first, Absent, Failed, On], |h, looks| {
                for was_off in [false, false, true] {
                    h.begin();
                    assert_eq!(h.was_off(soon()), was_off);
                }
                assert_eq!(looks.load(Ordering::SeqCst), 4, "one per hold");
            });
        }
    }

    #[test]
    fn a_look_that_hangs_holds_nothing_up() {
        let (holds, (go, wait)) = (Holds::default(), mpsc::channel::<()>());
        std::thread::scope(|s| {
            let h = &holds;
            s.spawn(move || {
                let first = std::cell::Cell::new(true);
                h.serve(
                    || {
                        if !first.replace(false) {
                            let _ = wait.recv();
                        }
                        Turned::On
                    },
                    |_| {},
                );
            });
            while !holds.looks().open {
                std::thread::yield_now();
            }
            holds.begin();
            holds.begin();
            assert!(!holds.was_off(Instant::now() + Duration::from_millis(20)));
            drop(go);
            assert!(holds.was_off(soon()));
            holds.end();
        });
    }

    #[test]
    fn without_a_lease_nothing_happens() {
        let h = Holds::default();
        h.begin();
        assert!(!h.was_off(soon()));
        h.end();
        // Ended before it began: only the first try, and it returns.
        h.serve(|| Turned::On, |_| {});
        h.begin();
        assert!(!h.was_off(soon()));
    }
}
