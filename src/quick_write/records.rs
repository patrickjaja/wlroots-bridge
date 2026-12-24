//! What each `quick-write` process has in the compositor, one file per process
//! in `$XDG_RUNTIME_DIR/claude-quick-write/<compositor>/<instance>/`. The other
//! processes of the same session share binds through it, and whoever comes after
//! a killed process (its guard, a running one, the next start) cleans up by it.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Short: the main loop waits for it.
const LOCK_WAIT: Duration = Duration::from_millis(400);

/// A process, safe against reused pids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    start: u64,
}

impl Process {
    pub fn of(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            start: super::start_time(pid)?,
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let (pid, start) = text.split_once(':')?;
        Some(Self {
            pid: pid.parse().ok()?,
            start: start.parse().ok()?,
        })
    }

    pub fn is_running(self) -> bool {
        super::start_time(self.pid) == Some(self.start)
    }
}

impl std::fmt::Display for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.pid, self.start)
    }
}

impl std::str::FromStr for Process {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::parse(s).ok_or_else(|| "not <pid>:<start time>".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved<T> {
    owner: Process,
    guard: Option<Process>,
    data: T,
}

/// One process's record as another process sees it.
#[derive(Debug, Clone)]
pub struct Entry<T> {
    pub pid: u32,
    /// `None`: an unreadable record.
    pub owner: Option<Process>,
    pub alive: bool,
    pub guard: Option<Process>,
    /// Its guard is still there and will finish the cleanup.
    pub guarded: bool,
    pub data: T,
}

/// Another process has the lock.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another Claude is busy with the keys")
    }
}

impl std::error::Error for Busy {}

/// Held while reading and changing records and shared binds.
pub struct Guarded(#[allow(dead_code)] File);

#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
    me: Process,
    guard: Option<Process>,
}

/// The directory for one compositor instance, without creating it.
pub fn dir(compositor: &str, instance: &str) -> Result<PathBuf> {
    let rt = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
    Ok(rt
        .join("claude-quick-write")
        .join(compositor)
        .join(instance))
}

fn file(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.json"))
}

/// Every record. An unreadable one counts as a dead process. Data this build
/// does not understand is `T::default()`, but its owner still counts.
pub fn read_all<T: DeserializeOwned + Default>(dir: &Path) -> Vec<Entry<T>> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let pid: u32 = name.to_str()?.strip_suffix(".json")?.parse().ok()?;
            let raw = std::fs::read(e.path()).ok()?;
            Some(
                match serde_json::from_slice::<Saved<serde_json::Value>>(&raw) {
                    Ok(s) => Entry {
                        pid,
                        owner: Some(s.owner),
                        alive: s.owner.is_running(),
                        guard: s.guard,
                        guarded: s.guard.is_some_and(Process::is_running),
                        data: serde_json::from_value(s.data).unwrap_or_default(),
                    },
                    Err(_) => Entry {
                        pid,
                        owner: None,
                        alive: false,
                        guard: None,
                        guarded: false,
                        data: T::default(),
                    },
                },
            )
        })
        .collect()
}

impl<T> Entry<T> {
    /// Is it the record a guard of `me` has to finish? `guard`: which one asks.
    /// After `deactivate` and `activate` the process has a new guard, and the
    /// old one must leave the new binds alone.
    pub fn is_for(&self, me: Process, guard: Option<Process>) -> bool {
        self.owner == Some(me) && (guard.is_none() || self.guard == guard)
    }
}

impl Records {
    /// Records of process `me`; creates the directory (private to the user).
    pub fn open(dir: &Path, me: u32, guard: Option<Process>) -> Result<Self> {
        // For its ownership and permission checks.
        cu_abort_watch::SharedBinding::in_dir(dir).with_context(|| format!("{}", dir.display()))?;
        Ok(Self {
            dir: dir.to_owned(),
            me: Process::of(me).unwrap_or(Process { pid: me, start: 0 }),
            guard,
        })
    }

    pub fn lock(&self) -> Result<Guarded> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join(".lock"))?;
        let until = Instant::now() + crate::ax::patient(LOCK_WAIT);
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(Guarded(f)),
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(Busy.into());
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    pub fn all<T: DeserializeOwned + Default>(&self) -> Vec<Entry<T>> {
        read_all(&self.dir)
    }

    /// A file all processes share. An error when it cannot be understood.
    /// Call with the lock held.
    pub fn shared<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        match std::fs::read(self.dir.join(name)) {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write_shared<T: Serialize>(&self, name: &str, data: &T) -> Result<()> {
        let tmp = self.dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(data)?)?;
        std::fs::rename(tmp, self.dir.join(name))?;
        Ok(())
    }

    /// The other processes' records.
    pub fn others<T: DeserializeOwned + Default>(&self) -> Vec<Entry<T>> {
        let mut all = self.all();
        all.retain(|e| e.pid != self.me.pid);
        all
    }

    pub fn write<T: Serialize>(&self, data: &T) -> Result<()> {
        let saved = Saved {
            owner: self.me,
            guard: self.guard,
            data,
        };
        let tmp = self.dir.join(format!(".{}.tmp", self.me.pid));
        std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
        std::fs::rename(tmp, file(&self.dir, self.me.pid))?;
        Ok(())
    }

    /// This process has a new guard.
    pub fn set_guard(&mut self, guard: Process) -> Result<()> {
        self.guard = Some(guard);
        self.change(self.me.pid, |s| s.guard = Some(guard))
    }

    fn change(&self, pid: u32, f: impl FnOnce(&mut Saved<serde_json::Value>)) -> Result<()> {
        let path = file(&self.dir, pid);
        let mut saved: Saved<serde_json::Value> = serde_json::from_slice(&std::fs::read(&path)?)?;
        f(&mut saved);
        let tmp = self.dir.join(format!(".{pid}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn remove(&self, pid: u32) {
        let _ = std::fs::remove_file(file(&self.dir, pid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alive_guarded_and_dead() {
        let d = std::env::temp_dir().join(format!("wlroots-bridge-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let me = std::process::id();
        let r = Records::open(&d, me, Process::of(me)).unwrap();
        {
            let _lock = r.lock().unwrap();
            assert!(r.lock().is_err(), "held");
        }
        r.write(&vec![1, 2]).unwrap();
        let all = r.all::<Vec<i32>>();
        assert_eq!(all.len(), 1);
        assert!(all[0].alive && all[0].guarded);
        assert_eq!(all[0].data, [1, 2]);
        assert!(r.others::<Vec<i32>>().is_empty());
        let this = Process::of(me).unwrap();
        assert!(all[0].is_for(this, None) && all[0].is_for(this, Some(this)));
        assert!(!all[0].is_for(this, Some(Process { pid: 1, start: 7 })));
        let dead = |d: &Path| read_all::<Vec<i32>>(d).iter().any(|e| !e.alive);
        assert!(!dead(&d));
        // Another build's data: the process still counts as running.
        r.write(&"new format").unwrap();
        let e = &r.all::<Vec<i32>>()[0];
        assert!(e.alive && e.data.is_empty());

        // Another pid's start time: a reused pid is not that process.
        let gone = Records {
            me: Process { pid: 1, start: 7 },
            guard: None,
            ..r.clone()
        };
        gone.write(&vec![3]).unwrap();
        let e = &r.others::<Vec<i32>>()[0];
        assert!(!e.alive && !e.guarded);
        assert!(dead(&d));
        r.remove(1);
        std::fs::write(d.join("99.json"), "{").unwrap();
        assert_eq!(r.others::<Vec<i32>>()[0].data, Vec::<i32>::new());
        let _ = std::fs::remove_dir_all(&d);
    }
}
