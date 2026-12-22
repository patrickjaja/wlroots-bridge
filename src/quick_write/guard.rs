//! A second process that outlives `quick-write` and cleans up after it, also
//! when it was killed: without it a SIGKILL while a card is up would leave
//! Enter, Escape and Tab taken away from every application.
//!
//! It is this program again, with `--guard-of`. Its stdin is a pipe whose write
//! end only the main process has, and it does nothing until that closes. It
//! knows nothing of the main process's state: the cleanup works from the record
//! file.
//!
//! It runs from a copy in memory: in an AppImage the file system the program is
//! on goes away with the app, and a page that is only read then kills the
//! process. After its start it needs sockets and `/proc`, no other file of ours.
//!
//! The main process looks after it and starts another one when it is
//! gone.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, anyhow};

use super::QuickWriteArgs;
use super::records::Process;

pub struct Guard {
    pub process: Process,
    /// With the write end of the pipe, closed by the kernel when this process
    /// ends, however it ends.
    child: Child,
}

impl Guard {
    pub fn start(args: &QuickWriteArgs) -> Result<Self> {
        let me = Process::of(std::process::id()).context("cannot read /proc")?;
        let copy = in_memory().inspect_err(|e| super::log(format!("no copy in memory: {e}")));
        let program = copy.as_ref().map_or_else(
            |_| "/proc/self/exe".to_owned(),
            // The child opens it before the descriptor closes.
            |f| format!("/proc/self/fd/{}", f.as_raw_fd()),
        );
        let mut cmd = Command::new(program);
        cmd.arg("quick-write")
            .arg(format!("--guard-of={me}"))
            .arg(format!("--own-pid={}", args.own_pid))
            .arg(format!("--hud-title={}", args.hud_title))
            .arg(format!("--app-id={}", args.app_id));
        if args.ax_lease {
            cmd.arg("--ax-lease");
        }
        let child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start the guard process")?;
        Ok(Self {
            process: Process::of(child.id()).ok_or_else(|| anyhow!("the guard ended"))?,
            child,
        })
    }

    /// Let it finish and end.
    pub fn release(mut self) {
        // Closes the pipe first. Waiting leaves no zombie behind.
        let wait = move || drop(self.child.wait());
        let _ = std::thread::Builder::new().name("guard".into()).spawn(wait);
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// This program as an anonymous file.
fn in_memory() -> std::io::Result<File> {
    // SAFETY: a valid name; the result is checked.
    let fd = unsafe { libc::memfd_create(NAME.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nobody else owns.
    let mut to = unsafe { File::from_raw_fd(fd) };
    std::io::copy(&mut File::open("/proc/self/exe")?, &mut to)?;
    Ok(to)
}

const NAME: &std::ffi::CStr = c"wlroots-bridge";

/// In the guard: own session, deaf to the signals sent to a group. Before any
/// thread starts.
pub fn detach() {
    // SAFETY: plain system calls on this process.
    unsafe {
        libc::setsid();
        // Else the process is called like the descriptor's number.
        libc::prctl(libc::PR_SET_NAME, NAME.as_ptr());
        for s in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            libc::signal(s, libc::SIG_IGN);
        }
    }
}

/// In the guard: return when the main process has ended.
pub fn wait_for_end() {
    let _ = std::io::copy(&mut std::io::stdin().lock().by_ref(), &mut std::io::sink());
}
