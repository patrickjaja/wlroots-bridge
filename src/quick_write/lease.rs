//! `--ax-lease`: keep the desktop's accessibility switch (`IsEnabled`) on while
//! this process runs, through cu-atspi's lease. The lease remembers who turned
//! it on and never touches it while a screen reader runs. When this process is
//! killed, its guard gives the lease back.

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use cu_atspi::Outcome;

/// How long the exit waits; the guard finishes what is left.
const WAIT: Duration = Duration::from_millis(1000);

pub struct Lease {
    taken: Receiver<()>,
}

impl Lease {
    /// Returns at once; the bus work happens on a thread.
    pub fn take() -> Self {
        let (tx, taken) = mpsc::channel();
        let work = move || {
            match cu_atspi::blocking::enable(std::process::id()) {
                Ok(Outcome::Ok(_)) => {}
                Ok(Outcome::Unavailable(u)) => {
                    super::log(format!("accessibility lease: {}", u.hint));
                }
                Err(e) => super::log(format!("accessibility lease: {}", e.0)),
            }
            let _ = tx.send(());
        };
        if let Err(e) = std::thread::Builder::new()
            .name("ax-lease".into())
            .spawn(work)
        {
            super::log(format!("accessibility lease: {e}"));
        }
        Self { taken }
    }

    /// `false`: not given back yet; see [`restore`].
    pub fn give_back(self) -> bool {
        // Give back only what was taken: wait for a lease still in progress.
        self.taken.recv_timeout(WAIT) != Err(mpsc::RecvTimeoutError::Timeout) && restore()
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
