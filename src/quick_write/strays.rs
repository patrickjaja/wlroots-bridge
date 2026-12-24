//! "Another key was pressed" on Umbriel, from the reports of [`super::activity`].
//!
//! Pointer motion has to be told apart: a cursor capture session of the output reports it in the same batch,
//! also when the cursor moved by less than a pixel. (No frame is ever captured.)
//! What is left are keys and the wheel. A click refreshes the cursor and looks
//! like such a tiny motion: it is not reported.
//!
//! A hidden cursor (GTK hides it while the user types) reports no motion, but the
//! first motion makes the application show it again (measured with GTK, foot,
//! Chromium and X11: within 13 ms). An input event waits for that.
//!
//! There is one connection per watch. Everything here ends with it.

use std::collections::BTreeSet;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use wayland_client::protocol::{wl_output, wl_pointer, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1 as notification, ext_idle_notifier_v1 as notifier,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1 as source, ext_output_image_capture_source_manager_v1 as sources,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1 as cursor,
    ext_image_copy_capture_manager_v1 as capture,
};

use super::clipboard::poll;
use crate::conn::{Conn, Globals};

/// Motion is reported in the same batch as the input event (measured: 4 us
/// later). A redraw that a key causes repeats the cursor's position too, but at
/// the next frame.
const SAME: Duration = Duration::from_millis(1);
/// How long an input event waits for a second hold key's own event to overtake
/// it: that is no other key.
const SHOWN: Duration = Duration::from_millis(15);
/// How long it waits for a hidden cursor to appear.
const HIDDEN: Duration = Duration::from_millis(100);
/// How long the start may take.
const START: Duration = Duration::from_millis(120);

/// Can it work with these globals?
pub fn available(g: &Globals) -> bool {
    super::activity::available(g)
        && g.image_copy_capture.is_some()
        && g.output_capture_source.is_some()
}

// ---------------------------------------------------------------- decision

/// Pure: which input events were another key.
#[derive(Debug, Default)]
struct Inputs {
    /// Not yet known to be motion, and how long that takes.
    open: Option<(Instant, Duration)>,
    /// Outputs that show the cursor.
    shown_on: BTreeSet<usize>,
}

impl Inputs {
    fn input(&mut self, now: Instant) {
        let wait = if self.shown_on.is_empty() {
            HIDDEN
        } else {
            SHOWN
        };
        self.open.get_or_insert((now, wait));
    }

    fn enter(&mut self, output: usize) {
        self.shown_on.insert(output);
        self.open = None;
    }

    /// Not a sign of motion: an application that hides the cursor when a key is
    /// pressed causes it too.
    fn leave(&mut self, output: usize) {
        self.shown_on.remove(&output);
    }

    fn moved(&mut self, output: usize, now: Instant) {
        // Hiding the cursor changes its hotspot as well.
        let same = |(at, _)| now.saturating_duration_since(at) <= SAME;
        if self.shown_on.contains(&output) && self.open.is_some_and(same) {
            self.open = None;
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.open.map(|(at, wait)| at + wait)
    }

    /// Was the open event another key? Forgets it when its time is up.
    fn stray(&mut self, now: Instant) -> bool {
        let up = self.deadline().is_some_and(|t| now >= t);
        if up {
            self.open = None;
        }
        up
    }
}

// ----------------------------------------------------------------- Wayland

struct State(Inputs);

impl Dispatch<notification::ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &notification::ExtIdleNotificationV1,
        event: notification::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // `Idled` follows at once.
        if let notification::Event::Resumed = event {
            state.0.input(Instant::now());
        }
    }
}

impl Dispatch<cursor::ExtImageCopyCaptureCursorSessionV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &cursor::ExtImageCopyCaptureCursorSessionV1,
        event: cursor::Event,
        output: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            cursor::Event::Enter => state.0.enter(*output),
            cursor::Event::Leave => state.0.leave(*output),
            _ => state.0.moved(*output, Instant::now()),
        }
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_pointer::WlPointer);
delegate_noop!(State: notifier::ExtIdleNotifierV1);
delegate_noop!(State: sources::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: source::ExtImageCaptureSourceV1);
delegate_noop!(State: capture::ExtImageCopyCaptureManagerV1);

fn set_up() -> Result<(Conn, EventQueue<State>, State)> {
    let conn = Conn::connect()?;
    let missing = || anyhow!("the compositor does not report the cursor");
    let g = &conn.globals;
    let (copy, src) = (
        g.image_copy_capture.ok_or_else(missing)?,
        g.output_capture_source.ok_or_else(missing)?,
    );
    let has_pointer = conn.seat_has(wl_seat::Capability::Pointer);
    let mut queue = conn.conn.new_event_queue::<State>();
    let qh = queue.handle();
    let seat = conn.bind_seat(&qh)?;
    super::activity::notifier(&conn, &qh)?.get_input_idle_notification(0, &seat, &qh, ());
    // Without a pointer there is no motion to tell apart.
    let mut state = State(Inputs::default());
    if has_pointer {
        let copy: capture::ExtImageCopyCaptureManagerV1 = conn.bind(copy, 1, &qh, ());
        let src: sources::ExtOutputImageCaptureSourceManagerV1 = conn.bind(src, 1, &qh, ());
        let pointer = seat.get_pointer(&qh, ());
        for (n, output) in conn.output_names().iter().enumerate() {
            let output = conn.bind_wl_output(*output, &qh);
            let from = src.create_source(&output, &qh, ());
            copy.create_pointer_cursor_session(&from, &pointer, &qh, n);
        }
    } else {
        state.0.shown_on.insert(usize::MAX);
    }
    queue.roundtrip(&mut state).context("input activity")?;
    // Motion before the watch.
    state.0.open = None;
    Ok((conn, queue, state))
}

/// `true`: another key was pressed. `false`: nobody waits any more.
fn follow(queue: &mut EventQueue<State>, state: &mut State, stop: &UnixStream) -> Result<bool> {
    loop {
        queue.dispatch_pending(state)?;
        if state.0.stray(Instant::now()) {
            return Ok(!poll([stop.as_raw_fd()], Some(Duration::ZERO))[0]);
        }
        queue.flush()?;
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let fd = read.connection_fd().as_fd().as_raw_fd();
        let left = state.0.deadline();
        let left = left.map(|t| t.saturating_duration_since(Instant::now()));
        let [stopped, readable] = poll([stop.as_raw_fd(), fd], left);
        if stopped {
            return Ok(false);
        }
        if readable {
            read.read()?;
        }
    }
}

/// Watches until it is dropped or has reported once.
pub struct Strays(#[allow(dead_code)] UnixStream);

impl Strays {
    /// `report` is called once: `Ok` for another key, `Err` when the watch broke
    /// off.
    pub fn watch(report: impl FnOnce(Result<()>) + Send + 'static) -> Result<Self> {
        let (mine, theirs) = UnixStream::pair()?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("strays".into())
            .spawn(move || {
                let (conn, mut queue, mut state) = match set_up() {
                    Ok(s) => s,
                    Err(e) => return drop(tx.send(Err(e))),
                };
                if tx.send(Ok(())).is_err() {
                    return;
                }
                match follow(&mut queue, &mut state, &theirs) {
                    Ok(true) => report(Ok(())),
                    Ok(false) => {}
                    Err(e) => report(Err(e)),
                }
                drop(conn);
            })?;
        rx.recv_timeout(START)
            .map_err(|_| anyhow!("the compositor does not answer"))??;
        Ok(Self(mine))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn a_key_is_input_without_motion() {
        let t0 = Instant::now();
        let mut i = Inputs::default();
        i.enter(0);
        i.input(at(t0, 100));
        assert!(!i.stray(at(t0, 100)), "motion may still follow");
        assert_eq!(i.deadline(), Some(at(t0, 100) + SHOWN));
        assert!(i.stray(at(t0, 120)));
        assert!(!i.stray(at(t0, 200)), "once");
        // The app draws what was typed: the cursor is reported again.
        i.input(at(t0, 300));
        i.moved(0, at(t0, 305));
        assert!(i.stray(at(t0, 320)));
        assert_eq!(i.deadline(), None);
    }

    #[test]
    fn motion_is_no_key() {
        let t0 = Instant::now();
        let mut i = Inputs::default();
        i.enter(1);
        for ms in 0..50 {
            i.input(at(t0, ms));
            i.moved(1, at(t0, ms));
            assert!(!i.stray(at(t0, ms + 1)));
        }
        assert!(!i.stray(at(t0, 500)));
        // Onto another output.
        i.input(at(t0, 600));
        i.leave(1);
        i.enter(2);
        assert!(!i.stray(at(t0, 700)));
    }

    #[test]
    fn a_key_that_hides_the_cursor() {
        let t0 = Instant::now();
        let mut i = Inputs::default();
        i.enter(0);
        i.input(at(t0, 100));
        i.leave(0);
        // The hotspot of the hidden cursor.
        i.moved(0, at(t0, 100));
        assert!(i.stray(at(t0, 120)));
    }

    #[test]
    fn a_hidden_cursor() {
        let t0 = Instant::now();
        let mut i = Inputs::default();
        // The application shows it at the first motion.
        i.input(at(t0, 100));
        assert!(!i.stray(at(t0, 130)));
        i.enter(0);
        assert!(!i.stray(at(t0, 300)));
        i.leave(0);
        // And not when a key is pressed.
        i.input(at(t0, 400));
        assert!(!i.stray(at(t0, 450)));
        assert!(i.stray(at(t0, 500)));
    }
}
