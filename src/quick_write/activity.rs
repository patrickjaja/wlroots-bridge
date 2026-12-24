//! "Something was typed, clicked or moved": the only sign of a foreign key
//! during a hold on compositors whose key binds take the key away from the
//! application (Umbriel, Wayfire), so that watching by binds is out. It comes from
//! `ext_idle_notifier_v1`: with a timeout of 0 the compositor reports every input
//! event, whichever window has the focus, but not which one it was. Nothing is
//! asked for outside a hold.
//!
//! What was no key is told apart by what the compositor offers: Umbriel by a
//! cursor capture session ([`super::strays`], which has to read both from one
//! connection), Wayfire by the pointer position and its other events
//! ([`super::wayfire`], which uses [`Activity`]).

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Instant;

use anyhow::{Result, anyhow};
use wayland_client::protocol::wl_seat;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

use super::clipboard::{pipe, poll};
use crate::conn::{Conn, Globals};

/// From version 2 on a running video does not keep the reports back.
pub fn available(g: &Globals) -> bool {
    g.idle_notifier.is_some_and(|b| b.version >= 2) && g.seat.is_some()
}

/// The notifier. A notification with a timeout of 0 sends `resumed` for every
/// input event (`idled` follows at once).
pub fn notifier<D>(conn: &Conn, qh: &QueueHandle<D>) -> Result<ExtIdleNotifierV1>
where
    D: Dispatch<ExtIdleNotifierV1, ()> + 'static,
{
    let global = conn.globals.idle_notifier;
    let global = global
        .filter(|_| available(&conn.globals))
        .ok_or_else(|| anyhow!("the compositor does not report input activity"))?;
    Ok(conn.bind(global, 2, qh, ()))
}

/// Called with the number given to [`Activity::begin`].
type Report = Box<dyn FnMut(u32, Instant) + Send>;

struct State(Report);

wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(State: ignore ExtIdleNotifierV1);

impl Dispatch<ExtIdleNotificationV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        round: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, ext_idle_notification_v1::Event::Resumed) {
            (state.0)(*round, Instant::now());
        }
    }
}

pub struct Activity {
    conn: Conn,
    qh: QueueHandle<State>,
    seat: wl_seat::WlSeat,
    notifier: ExtIdleNotifierV1,
    current: Option<ExtIdleNotificationV1>,
    /// Closed: the thread ends.
    _stop: OwnedFd,
}

impl Activity {
    pub fn start(report: Report) -> Result<Self> {
        let conn = Conn::connect()?;
        let queue = conn.conn.new_event_queue::<State>();
        let qh = queue.handle();
        let seat = conn.bind_seat(&qh)?;
        let notifier = notifier(&conn, &qh)?;
        let (stopped, stop) = pipe()?;
        let name = std::thread::Builder::new().name("activity".into());
        name.spawn(move || {
            if let Err(e) = read(queue, State(report), &stopped) {
                super::log(format!("input activity: {e:#}"));
            }
        })?;
        Ok(Self {
            conn,
            qh,
            seat,
            notifier,
            current: None,
            _stop: stop,
        })
    }

    /// Report every input event from now on, as `round`.
    pub fn begin(&mut self, round: u32) -> Result<()> {
        self.end();
        self.current = Some(
            self.notifier
                .get_input_idle_notification(0, &self.seat, &self.qh, round),
        );
        self.conn.conn.flush()?;
        Ok(())
    }

    pub fn end(&mut self) {
        if let Some(n) = self.current.take() {
            n.destroy();
            let _ = self.conn.conn.flush();
        }
    }
}

fn read(mut queue: EventQueue<State>, mut state: State, stop: &OwnedFd) -> Result<()> {
    loop {
        queue.dispatch_pending(&mut state)?;
        queue.flush()?;
        // `None`: events are already queued, dispatch them first.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let fd = guard.connection_fd().as_raw_fd();
        let [wayland, stopped] = poll([fd, stop.as_raw_fd()], None);
        if stopped {
            return Ok(());
        }
        if wayland {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}
